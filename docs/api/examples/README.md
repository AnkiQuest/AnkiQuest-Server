# API examples

Real responses from the server's handlers for the endpoints the Android app uses. `src/api_examples.rs` builds a small server with fixed data and a clock pinned to Wednesday 28 October 2026, 10:30 UTC, calls each route and compares the answer with these files, so `cargo test` fails when a response changes shape.

Regenerate after an intended change and commit the result:

```sh
UPDATE_API_EXAMPLES=1 cargo test api_examples
```

Random values are replaced, numbered in order of appearance: device tokens by `example-token-N`, win link tokens by `example-link-N`, device ids by `example-device-N`, group invite codes by `example-invite-N`, app sign-in tickets by `example-ticket-N`, two-factor secrets by `example-secret-N`, recovery codes by `example-recovery-N`, companion pack hashes by `example-pack-N`.

| file | request |
|---|---|
| `capabilities.json` | `GET /api/capabilities` |
| `sign_up.json` | `POST /api/accounts` |
| `sign_in.json` | `POST /api/accounts/tokens` |
| `devices.json` | `GET /api/devices/{user}` |
| `upload.json` | `POST /api/reviews/{user}` |
| `observations.json` | `POST /api/observations/{user}`: two cards from AnkiQuest Lite, one seen before, and a day's count with a card no state covers |
| `leaderboard_observed.json` | `GET /api/leaderboard` for that player: `xp_source` is `observed` |
| `share_to_friends.json` | `POST /api/share/{user}` `{"win", "to": "friends"}` |
| `share_to_link.json` | `POST /api/share/{user}` `{"win", "to": "link"}` |
| `share_moment.json` | `POST /api/share/{user}` `{"moment": {"conquest"}, "to": {"friends"}, "note"}` |
| `activity_share_note.json` | `GET /api/activity/{user}?limit=1` for the chosen recipient, with the sender's note on the shared moment |
| `share_moment_group.json` | `POST /api/share/{user}` `{"moment": {"key"}, "to": {"groups"}}` |
| `share_place.json` | `POST /api/share/{user}` `{"moment": {"place": 1}, "to": {"friends"}, "note"}` |
| `share_undo.json` | `DELETE /api/share/{user}/{win}`, taking a moment sent by hand back |
| `share_undo_send.json` | `DELETE /api/share/{user}/{win}?until={undo_until}`, taking one send back |
| `react.json` | `POST /api/react/{user}` |
| `profile.json` | `GET /api/profile/{user}`, owner view with `goal` |
| `leaderboard.json` | `GET /api/leaderboard` |
| `leaderboard_day.json` | `GET /api/leaderboard?period=day` |
| `week.json` | `GET /api/week` |
| `player_profile.json` | `GET /api/profile/{user}` for another player, as the leaderboard opens it: no `goal` |
| `rank.json` | `POST /api/rank/{user}` |
| `notifications.json` | `GET /api/notifications/{user}`: a celebration with `win`, a friend's `share` with `image` and `reacted`, a `reaction` |
| `activity.json`, `activity_older.json` | `GET /api/activity/{user}?limit=2`, then its `next_before`: unread/action counts, attention rows and pagination |
| `goal.json` | `GET /api/goal/{user}` |
| `sharing.json` | `GET /api/sharing/{user}` |
| `wins.json` | `GET /api/wins/{user}` |
| `decks.json` | `GET /api/decks/{user}` |
| `companion.json` | `GET /api/companion/{user}` |
| `pack_upload.json` | `POST /api/packs/{user}` with a companion pack zip (`docs/companion-packs.md`); the hash is `example-pack-1` |
| `pack_visibility.json` | `PUT /api/packs/{user}/{sha256}` `{"visibility": "friends"}` |
| `packs.json` | `GET /api/packs/{user}`: the player's packs, bytes used and the limits |
| `packs_friends.json` | `GET /api/packs/{user}/friends` for a friend of that player |
| `settings.json` | `GET /api/settings/{user}` |
| `settings_save.json` | `PUT /api/settings/{user}`, with a key the server does not know and keeps |
| `settings_countdowns.json` | `PUT /api/settings/{user}` with a `countdowns` list: an exam with a deck and an event without |
| `settings_optimize_reminder.json` | `PUT /api/settings/{user}` with the optimize reminder snoozed |
| `streak_freezes.json` | `GET /api/streak-freezes/{user}` |
| `challenges.json` | `GET /api/community/challenges/{user}`: an invitation for the player, a goal in progress, one reached, one ended early, and the weekly suggestion |
| `challenge_create.json` | `POST /api/community/challenges/{user}` with a `request_id` |
| `challenge_action.json` | `POST /api/community/challenges/{user}/{id}` `{"action": "accept"}` |
| `terms.json` | `GET /api/terms/{user}` on a server with terms of use |
| `terms_accept.json` | `POST /api/terms/{user}` `{"version"}` |
| `terms_required.json` | the `403` of any post by a player who hasn't accepted the current terms |
| `mute.json` | `POST /api/social/{user}` `{"action": "mute", "user"}` |
| `group_create.json` | `POST /api/social/{user}` `{"action": "create_group", "name"}`: the new group with its invite code |
| `social.json` | `GET /api/social/{user}`: a friend, a request each way, a muted player, a group the player owns and one they joined |
| `invite.json` | `GET /api/invites/{code}` |
| `group_invite.json` | `POST /api/social/{user}` `{"action": "invite", "group", "user"}`: the owner's overview with `invited` |
| `social_invitation.json` | `GET /api/social/{user}` for the invitee: `invitations` |
| `group_invite_accept.json` | `POST /api/social/{user}` `{"action": "accept_invite", "group"}` |
| `message.json` | `POST /api/messages/{user}` `{"to", "message"}` |
| `activity_messages.json` | `GET /api/activity/{user}?category=messages` for the recipient: a `message` and a `group_invite` |
| `social_change.json` | `POST /api/social/{user}` `{"action": "befriend", "user"}`, accepting a request |
| `records.json` | `GET /api/records` |
| `study.json` | `GET /api/study/{user}`: three study days and a day off |
| `sign_in_methods.json` | `GET /api/sign-in/{user}`: a password and a linked GitHub |
| `sign_in_methods_token_only.json` | `GET /api/sign-in/{user}` for a player from the configuration: `"sign_in": "token_only"` |
| `password_set_token_only.json` | `POST /api/sign-in/{user}` `{"action": "password", "password", "sign_out_others": false}` from that player's token: now an account with a password |
| `account.json` | `GET /api/accounts/{user}` |
| `password_change.json` | `POST /api/sign-in/{user}` `{"action": "password", "current", "password", "sign_out_others": false}` |
| `devices_sign_out.json` | `POST /api/devices/{user}` `{"action": "sign_out_others"}` |
| `sign_in_browser.json` | `POST /api/sign-in/{user}` `{"action": "browser", "provider", "purpose": "reauth"}` |
| `two_factor.json` | `GET /api/two-factor/{user}`, two-factor off |
| `two_factor_begin.json` | `POST /api/two-factor/{user}` `{"action": "begin"}` |
| `two_factor_enable.json` | `POST /api/two-factor/{user}` `{"action": "enable", "password", "code"}` |
| `sign_in_second_factor.json` | `POST /api/accounts/tokens` without `code` for an account with two-factor on: `401` |
| `two_factor_disable.json` | `POST /api/two-factor/{user}` `{"action": "disable", "password", "code"}` with a recovery code |
| `reminders.json` | `GET /api/community/reminders/{user}`: the defaults, every reminder off |
| `reminders_save.json` | `POST /api/community/reminders/{user}` with every setting |
| `unlocks_save.json` | `POST /api/unlocks/{user}` `{"unlock": "bluma"}`, for a player who has Bluma. A found chibi is asked for the same way, `{"unlock": "anki_tan_chibi"}`, and answers the same shape; it has no example while she is planned (`400`) |
| `unlocks_save_released.json` | The same request from a released client, `{"unlock": "cow"}` without `bluma` in `X-AnkiQuest-Companion-Art`: Bluma by her old id `cow` |
| `unlocks.json` | `GET /api/unlocks/{user}`: Bluma unlocked, with the progress toward Ankilope and Anki-tan |
| `notifications_companion.json` | `GET /api/notifications/{user}` after 10 hours of study: the moment `companion:bluma` with its win |
| `community.json` | `GET /api/community?year=2026&month=10`: the competition calendar, weeks and seasons |
| `conquest.json` | `GET /api/conquests/{user}/{at}`, the owner's view of a labelled conquered card |
| `conquest_tell.json` | `POST /api/conquests/{user}/{at}/tell` |
| `conquest_untell.json` | `DELETE /api/conquests/{user}/{at}/tell`, taking telling friends back |
| `leaderboard_global_hidden.json` | `GET /api/leaderboard?scope=global` for a player with a private profile and `"shown": false`. The viewer gets a full row and sees summaries for public players outside their circle. |
| `global_leaderboard_on.json` | `POST /api/decks/{user}` `{"decks": [], "global_leaderboard": true}` |
| `leaderboard_global.json` | `GET /api/leaderboard?scope=global&period=day`: the viewer's own row and a stranger with a private profile who turned it on |
| `crash_report.json` | the body of `POST /api/crash-reports`: an ACRA report as the app sends it, written by hand. The answer is `204` with no body |
| `crash_report_stored.json` | what the server stores of `crash_report.json`, checked by `src/crash_reports.rs` |
| `leaderboard_locked.json` | `GET /api/leaderboard` for a new account with no review uploaded yet, whose friend studies: empty, with `X-Ankiquest-Locked: upload_first` |
| `activity_locked.json` | `GET /api/activity/{user}?limit=2` for the same account: `"locked": "upload_first"` |
| `donation_upload.json` | `PUT /api/donations/{user}/{device}` with the export of the current device: the stored donation |
| `donations.json` | `GET /api/donations/{user}`: the account's stored donations, without the files |
| `campaign_withdrawals.json` | `GET /api/campaign/withdrawals`: the withdrawn campaign ids; `PUT /api/donations/{user}/withdrawal` before it answers `204` with no body |

The Android repository's CI fetches these files and parses them with the app's real client code. AnkiQuest-Desktop's CI exercises the add-on's client and consumers against the same recordings in its `tests/test_desktop_contract.py` and the activity, board and social tests. A server response change that would break a client can therefore fail CI before deployment.
