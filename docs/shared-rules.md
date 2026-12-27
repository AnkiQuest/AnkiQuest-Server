# Shared rules

`crates/rules` (`ankiquest-rules`) holds rules the server and both clients compute, written once
in Rust, the way Anki shares its Rust core with AnkiDroid through Anki-Android-Backend. Until now
each rule existed three times (Rust on the server, Kotlin on Android, Python in the add-on), kept in
line only by the cases in `tests/fixtures/*.json`. The fixtures stay: they test every caller of the
crate, the bindings included.

```
crates/rules (Rust, in AnkiQuest-Server)
  ├─ server: uses it directly
  ├─ UniFFI → Kotlin + .so per ABI → Android fork and Lite (AAR)
  ├─ UniFFI → Python + native lib per OS → desktop add-on, rules Python needs
  └─ crates/rules-wasm → one .wasm (rules-<N> release) → desktop add-on's web views
```

## What is shared

The pilot rule is today's day verdict (`tests/fixtures/day_verdicts.json`).

- `today_verdict(server: ServerDay, pending: Vec<PendingReview>, now_ms: i64) -> DayVerdict`:
  what the server's profile said about today, with the reviews the client has not uploaded. A
  `PendingReview` without `time_ms` is an observed answer from AnkiQuest Lite.
  `DayVerdict` is `Ended` (the answer is about a day that has ended) or `Today { verdict }`.
  `TodayVerdict` has the fixture's fields: `met`, `streak_state`, `streak`, `reviews`, `observed`,
  `time_ms`, `minutes`, `streak_minutes`, `unsent`, `label`.
- `StreakState` (`studied`, `unverified`, `pending`, `protected`) and `DayLabel` (`studied`,
  `unverified`, `protected`, `short`, `pending`, `unknown`).
- `meets_minimum(reviews, time_ms, needed_ms)`: whether a day counts toward the streak. Rust only;
  the server uses it for every day it judges.

Historical streak and freeze replay (`tests/fixtures/history_streak.json`) is also shared. A
caller supplies the counted-day verdict, whether the day has ended, skipped/rest-day facts,
and freeze protection. The caller still derives those facts from reviews and the collection clock.

- `advance_history_day(bank, day) -> HistoryStep`: update the streak and bank, distinguishing
  counted, open, clock-skipped, rested, freeze-spent and broken days. The legacy cutover drops
  unspent automatic rewards without changing the historical streak.
- `award_quest_freeze(freezes, day) -> QuestFreezeAward`: after the streak step, apply at most
  one quest reward for that day's first completed set, at or before now. The cap is three.
  The legacy automatic award remains part of its daily replay only.

Review XP and levels (`tests/fixtures/review_xp.json`) use only numbers and the
weighting policy. The Rust, Kotlin and Python checks read the same cases.

- `review_xp` uses the answer kind, previous interval, weighting, number of earlier
  answers to this card on this study day, and combo. Pass zero for the combo on
  observed answers. Counts without a card have zero previous answers.
- `day_review_xp` applies the streak bonus once to the unrounded sum. Add quest
  and achievement rewards separately.
- `level_for` maps total XP to the profile's level, XP already earned in this level
  and XP needed for the next one.

The optimize reminder (`tests/fixtures/optimize_reminder.json`): when to remind the player to run
Anki's Optimize All Presets. The server only validates its state, the synced setting
`optimize_reminder`; the clients compute the rule. Until they use the bindings, each keeps its own
copy (`AnkiquestOptimizeReminder.kt`, `addon/optimize_reminder.py`), tested against the same cases.

- `preset_scheduler(flags: PresetFlags) -> PresetScheduler` (`sm2`, `fsrs`, `rwkv_curve`,
  `rwkv_instant`): a preset's scheduler from `fsrs`, `rwkvReviewEnabled` and
  `rwkvReviewInstantOrderEnabled`.
- `optimized_at_ms(today, day_cutoff, last_optimized_day) -> Option<i64>`: when Optimize All
  Presets last ran, in epoch milliseconds: the end of the collection day `lastFsrsOptimize`, with
  that collection's day boundaries.
- `is_answer(revlog_type, ease)`: which revlog entries count as answers; those with ids from
  `optimized_at_ms` are the answers since the last optimization.
- `optimize_verdict(inputs: OptimizeInputs, state: OptimizeState) -> OptimizeVerdict`: `Off`,
  `NoFsrs`, `Snoozed`, `Dismissed`, `TooSoon`, `TooFewReviews` or `Remind { since, wording }`.
  `OptimizeInputs` holds `now_ms` and `last_optimized_ms`.
- `optimize_next(state, event, now_ms, last_optimized_ms) -> OptimizeState`: the state after
  snooze, dismiss, turn off or turn on. `OptimizeState` is `On`, `Off`, `Snoozed { until_ms }` or
  `Dismissed { optimized_ms }`, in the setting's JSON with the `serde` feature. Times are epoch
  milliseconds, so the synced state means the same on every device.

The donation prompt (`tests/fixtures/donation_prompt.json`) asks about both recipients
together. The prompt setting (`donation_prompt`) syncs. Consent lives on the server for
the authenticated account and the collection's synced donation ID. All devices with this
collection use the same ID. The disclosure must explain this before enrollment.

- `donation_verdict(inputs)` returns `NoExport`, `Unverified`, `NoDisclosure`, `Enrolled`,
  `OptedOut`, `NeverAsk`, `AskLater` or `Ask`. Only `Ask` shows the prompt. A verified
  unregistered collection has two undecided recipients. Pass no consent for an unavailable
  lookup, an account mismatch or a changed collection. Never infer consent from local data.
- `donation_moment_verdict(inputs, moment)` is the same verdict at the three moments a client may
  ask: `FirstStart`, `SignUp` and `RwkvOn`. After a refusal or after withdrawing from both
  recipients, only `RwkvOn` asks, once.
- `donation_moment_answer(prompt, consent, moment, answer, now_ms)` returns the prompt state after
  `Yes`, `NotNow`, `No` or `Withdraw`. Pass no moment for a withdrawal in the settings. It never
  changes consent.
- `donation_next(step, event, now_ms, disclosure, export)` computes the requested change.
  Yes and TurnOn request enrollment for both recipients. TurnOffServer and TurnOffCampaign
  retract independently, even without export support. A retracted ID stays retired for
  that recipient. If the disclosure changes after one recipient was retracted, stop
  uploads to the other as well. The single enrollment question covers both, so it
  cannot renew just one recipient. Keep the opt-out and do not prompt again. Only
  an explicit new enrollment for both on a fresh ID can resume uploads. No and
  Don't ask again change only the synced prompt. Wait for the server to confirm changes.
- `donation_uploads(consent, recipient, disclosure, export)` requires a fresh server response,
  an available export and an active choice for that recipient under the current positive
  disclosure version. Never pass a proposed change as authorization. Check before export,
  before each request and during transfer. Cancel when the account, ID or consent changes
  or can no longer be verified. The server must also recheck before committing the file.

These functions do not persist consent, send data or delete it. Keep donations off until
the server and clients implement enrollment, retraction, cancellation and deletion together.

The daily goal's cards (`tests/fixtures/daily_goal_cards.json`): which due cards count toward
today's part of the goal and which are the overdue backlog. The study queue buries a card when a
sibling gathered before it comes from a deck whose preset buries that kind, so the goal leaves
buried cards out of today, as the study screen does. Until the clients use the bindings, each keeps
its own copy (`AnkiquestDailyGoal.kt`, `addon/goals.py`), tested against the same cases.

- `goal_cards(cards: Vec<GoalCard>, today) -> GoalCards`: `due_today` and `backlog`. A `GoalCard`
  has `note`, `kind` (`Learning`, `DayLearning`, `Review`, in gather order), `day`, and its home
  deck preset's `bury_reviews` and `bury_day_learning`. Overdue reviews always count in the
  backlog; reviews after today count nowhere. New cards come from Anki's deck list, which applies
  burying itself.

The first rule in the WebAssembly module is the review heatmap's colour level
(`intensity_cases` in `tests/fixtures/review_heatmap.json`):

- `heatmap_intensity(count, daily_average) -> u8`: 0 for no reviews, then up to half the reviews
  per study day, up to the average, up to twice it, and more (4). An average under one counts as
  one. Exported through UniFFI too.

The crate is pure: no IO, no async, no server code. Its features:

- `ffi`: the UniFFI exports (proc macros, no UDL).
- `serde`: the server's JSON names.
- `bindgen`: the `uniffi-bindgen` binary.

## How clients get it

The `Shared rules` workflow (`.github/workflows/rules.yml`) builds, on every pull request and
`master` push:

| Artifact | Contents |
| --- | --- |
| `ankiquest-rules-bindings` | `kotlin/org/ankiquest/rules/ankiquest_rules.kt`, `python/ankiquest_rules.py` |
| `ankiquest-rules-android` | `libankiquest_rules-android-<abi>.so` for arm64-v8a, armeabi-v7a, x86 and x86_64 (API 24, NDK r28c, 16 KB pages), `ankiquest_rules.kt`, `SHA256SUMS`: the output of `crates/rules/build-android.sh` |
| `ankiquest-rules-<os>-<arch>` | the library for linux-x86_64, linux-aarch64, windows-x86_64, macos-arm64 or macos-x86_64, `ankiquest_rules.py`, `SHA256SUMS` |
| `ankiquest-rules-wasm` | `ankiquest_rules.wasm`, `SHA256SUMS` |

The Kotlin bindings need JNA (`net.java.dev.jna:jna:<version>@aar` on Android). The Python module
loads the library next to it with `ctypes`; it is not a compiled extension, so one library works
with every Python version, Anki's bundled one included. CI runs it on Python 3.9 (Anki 24.11) and
3.13 on all three operating systems, and the Kotlin on the JVM, against the fixture cases.

There is no AAR: the Android app compiles the Kotlin sources with its own Kotlin version, with
warnings as errors, and packs the libraries as its own `jniLibs`. The JVM check here compiles the
bindings with warnings as errors too, so a UniFFI update that adds a warning fails here first.

## Reproducible builds

A commit always builds the same bytes, so a client can check what it ships against the server's
CI:

- `crates/rules/rust-toolchain.toml` pins the toolchain for builds run in `crates/rules`.
- `--locked` builds with the workspace `Cargo.lock`.
- The `bindings` profile (root `Cargo.toml`): `opt-level = "s"`, LTO, one codegen unit, stripped,
  `panic = "unwind"` so UniFFI turns a panic into an exception instead of ending the app.
- No build id on Linux and Android (`-Wl,--build-id=none`), `/Brepro` on Windows; ld64 already
  derives the macOS UUID from the contents. `--remap-path-prefix` removes the checkout and Cargo
  paths.
- CI builds every library twice from a clean target directory and fails unless the hashes match.
  The Android libraries and Kotlin bindings come from `crates/rules/build-android.sh <out>`, which
  writes them under their release names with a `SHA256SUMS`; CI runs it a second time from another
  folder with another `CARGO_HOME`, so the bytes depend on neither. It needs the Android targets of
  the pinned toolchain, NDK r28c in `ANDROID_NDK_HOME` and cargo-ndk 4.1.2, and checks the last two.
  Its output folder is what the Android app's build takes as `ANKIQUEST_RULES_DIR`; the app's
  F-Droid build runs it at the commit of the release the app records.

Bindings are generated from an unstripped debug build, since stripping removes the UniFFI metadata
symbols; they do not depend on the target.

## Phase 2

Each client replaces its day-verdict code with the bindings and keeps running
`day_verdicts.json` against them:

- **Android fork**: take the Kotlin sources and the four Android libraries from the newest rules
  release at build time, add JNA, and swap each Kotlin rule for its binding, starting with the
  optimize reminder. Measure the APK size per ABI before and after.
- **Lite `:ankiquest-core`** (AnkiQuest-Android#421): the same, inside the module.
- **Desktop add-on**: ship the five desktop libraries and `ankiquest_rules.py` from the newest rules
  release, load the one for the running platform, and swap the Python rule. Measure on Anki 24.11
  and the newest Anki on Linux (x86_64 and aarch64), Windows and macOS (arm64 and x86_64), and the
  AnkiWeb package size before and after.

Clients take the bytes from the newest `rules-<N>` release (below), checked by SHA-256, not from workflow
artifacts, which expire after 90 days; building from source in every client CI would repeat the
toolchain and platform matrix for the same bytes. Building from source stays possible, and
reproducible, for anyone who wants to check.

## WebAssembly for web views

`crates/rules-wasm` (`ankiquest-rules-wasm`) builds the crate for `wasm32-unknown-unknown` as one
module for every operating system and CPU. Like `crates/i18n-wasm` it uses no bindgen: the module
imports nothing, and a page instantiates it with an empty import object and calls the exports with
plain numbers. Rules that take or return text will pass UTF-8 through `alloc` and `dealloc`, as
`crates/i18n-wasm` does.

| Export | Meaning |
| --- | --- |
| `abi_version() -> u32` | 1. Changes whenever an export is removed or changes meaning. |
| `heatmap_intensity(count: u32, daily_average: f64) -> u32` | As above. |

`crates/rules-wasm/build.sh <out>` builds `ankiquest_rules.wasm` and `SHA256SUMS` from a clean
target directory with the pinned toolchain, the `wasm` profile and no machine paths. The `wasm` job
of the `Shared rules` workflow builds it twice, fails unless the bytes match, runs the fixture cases
through it in Node (`crates/rules-wasm/tests/`) and uploads the `ankiquest-rules-wasm` artifact.

### Releases

The `Rules release` workflow (`.github/workflows/rules-release.yml`) runs on `master` pushes that
touch the crates. It calls the `Shared rules` workflow, which builds and tests every form, and when
any asset's bytes differ from the latest `rules-<N>` release it publishes `rules-<N+1>` with:

- `ankiquest_rules.wasm`: the module.
- `ankiquest_rules.py`: the Python bindings.
- `ankiquest_rules.kt`: the Kotlin bindings (package `org.ankiquest.rules`).
- `libankiquest_rules-android-arm64-v8a.so`, `libankiquest_rules-android-armeabi-v7a.so`,
  `libankiquest_rules-android-x86.so`, `libankiquest_rules-android-x86_64.so`: the Android
  libraries, named after their ABI. In an APK each is `lib/<abi>/libankiquest_rules.so`.
- `libankiquest_rules-linux-x86_64.so`, `libankiquest_rules-linux-aarch64.so`,
  `ankiquest_rules-windows-x86_64.dll`, `libankiquest_rules-macos-arm64.dylib`,
  `libankiquest_rules-macos-x86_64.dylib`: the desktop libraries, named after their platform. Next
  to `ankiquest_rules.py` a library must carry its plain name (`libankiquest_rules.so`,
  `ankiquest_rules.dll`, `libankiquest_rules.dylib`), which is what the bindings load.
- `SHA256SUMS`: every asset.
- `ankiquest_rules.sigstore.json`: a Sigstore bundle with one SLSA build provenance attestation
  ([actions/attest-build-provenance](https://github.com/actions/attest-build-provenance)) whose
  subjects are every asset above, `SHA256SUMS` included. It is signed through Sigstore's public
  instance for `.github/workflows/rules-release.yml` running on `refs/heads/master` of this
  repository, and also stored here, so `gh attestation verify <asset> --repo
  AnkiQuest/AnkiQuest-Server --signer-workflow
  AnkiQuest/AnkiQuest-Server/.github/workflows/rules-release.yml --source-ref refs/heads/master`
  checks any asset.

Clients use server `master`, not a pinned commit, so they take the newest `rules-<N>` release when
they build or package: they list the releases, take the highest N, download the assets they need,
check each against that release's `SHA256SUMS` and against the attestation, and record the tag in
what they build, so a build can be traced and rebuilt from the same release.

The attestation check accepts an asset only when the bundle's signature, certificate chain and
transparency log entry verify against Sigstore's public trust root, the certificate was issued to
`https://github.com/AnkiQuest/AnkiQuest-Server/.github/workflows/rules-release.yml@refs/heads/master`
by `https://token.actions.githubusercontent.com`, and the asset's SHA-256 is one of the
attestation's subjects. `SHA256SUMS` alone only shows that the files belong together: whoever can
replace release assets can replace it too. The attestation shows that this workflow built them
from `master`. Clients cache what they verified by SHA-256 and use it offline without checking
again.

The F-Droid build of the Android app builds the libraries and the Kotlin bindings from this
repository's source with `crates/rules/build-android.sh`, at the tag of the release the app
records, so it needs neither the release's libraries nor the attestation. Its recipe is in
AnkiQuest-Android's `docs/fdroid/`.

The Android app's JVM unit tests (Robolectric) run the Kotlin bindings against the desktop library
of the machine they run on, from the same release, so the fixture cases test the crate there too.

## Which form each client uses

One crate, one set of fixtures, two compiled forms: native libraries through UniFFI, and the
WebAssembly module.

**Desktop add-on.** Anki's whole interface is Qt WebEngine pages (the deck list, the reviewer), so
every Anki the add-on supports has a WebAssembly engine; a Python fallback for a missing WebEngine
is never needed. The deck list is a trusted page whose content security policy only sets
`frame-ancestors`, so a page can compile a module.

| | WebAssembly in a web view | UniFFI library through `ctypes` |
| --- | --- | --- |
| Files to ship | one module, a few hundred bytes so far | one library per OS and CPU; Windows on arm64 is not built |
| Runs | inside the page, sandboxed; a fault cannot end Anki | in Anki's process |
| Called from | the page's script, asynchronously | Python, synchronously, any thread |
| Fits | rules whose result a page draws: heatmap, cards, moods on the Today panel | rules Python acts on: day verdicts for notifications and uploads, deck names in Qt dialogs |

So the add-on uses the module for what its pages draw, starting with the heatmap's colour levels,
and the UniFFI libraries, shipped in the add-on for the platforms Anki 24.11 and newer run on, for
rules Python needs synchronously: day verdicts, and deck names in Qt dialogs.

**Android.** The app draws its AnkiQuest views natively, not in a WebView, and its rules run
outside the UI (widgets, workers, notifications).

| | UniFFI and JNA (JNI) | WebAssembly on the JVM (Chicory) | WebAssembly in a WebView |
| --- | --- | --- | --- |
| Bindings | generated Kotlin types | hand-written marshalling | hand-written, plus a JavaScript bridge |
| Calls | synchronous, native speed | synchronous, interpreted or AOT-compiled | asynchronous, needs a WebView, unavailable to workers and widgets |
| Size | one `.so` per ABI plus JNA | the runtime jar plus one module | one module |
| State | built and tested in CI | not tried | not tried |

Android stays on UniFFI: it already builds reproducibly per ABI, the ABI split APKs ship one
library each, and the generated types keep the Kotlin side free of glue code. Chicory remains the
fallback if the native libraries or JNA become a size or F-Droid problem; the module would then
serve Android unchanged.

## Further rules

A local profile still needs the study-day boundaries, per-day review totals, combo and
repeat tracking, quest generation, achievement rewards, conquests, moments and companion
unlocks. The shared XP and streak functions take no account details or review text.
Calling them does not require network access or initiate a history upload.

Streak moods, card labels and deck names move into the crate one at a time, each with its fixture
and, where a page draws the result, an export in the module.
