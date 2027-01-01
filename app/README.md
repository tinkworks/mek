# mek's app

The app in [Rune](https://github.com/anomalyco/rune), for the web and the desktop. It is a Cargo
workspace of its own, pinned to one Rune revision. Every surface of `mek_ux::SURFACES` is its own
split chunk (`src/surfaces.rs`). Every button, key and palette row dispatches an action id of
`mek_ux::ACTIONS`, except those that only arrange the window (opening the palette, the panes) and
those that go somewhere: a surface, a concept, or a thing found by name (`FINDS`), each naming the
`mek` command that reads what it opens.
Until the backend is served, an action only says which `mek` command would run.

- `src/lib.rs`: the shell. Navigation follows four scopes (`mek_ux::TABS`): you, the
  organization, a directory and a repository, plus a change. There is one tab list (`tab_list`): a
  sidebar from a tablet up, one row under the top bar on a phone. It shows the person's pins
  (`mek_ux::nav`, `State::pins`; the Solo preset to start), each at the focused pane's scope or the
  nearest broader one, the open tab wherever it is, then "More" over the rest; the Everything preset
  shows the focused pane's scope's tabs, then yours. "Customize navigation" (`Sheet::Nav`, the
  palette's `app.nav.customize`) picks a preset and pins, unpins and reorders. A pinned saved view
  opens its surface filtered (`State::saved`, per pane); the surface says the command that lists
  the same, and "Show all" drops it. A new member starts on the org's `nav` setting. From a tablet up a person can put it in the row on top instead (`TabPlace`,
  the You menu or the palette's `app.tabs.place`, the app's own action like the panes'); it is
  never both. A breadcrumb ("northwind / payments / ledger ▾") is the switcher. It also draws
  the panes, and holds the command palette (Cmd-K or Ctrl-K), the keymap, routes under `/app`, the
  toast and the sheets.
- `src/welcome.rs`: the question after sign-up at `/app/welcome`, change request or pull request
  (`mek_ux::term`), and its switch in the You menu and the palette (`app.term.switch`). Every label of
  mek-ux's tables that names a change is drawn through `ui::say`, which says the person's word.
- `src/account.rs`: the signed-in account, which keeps that word and the windows left open, and opens them on
  another device. Signed out, nothing is sent.
- `src/panes.rs`: split panes, as a tree of splits. Split right or down, close (the sibling takes
  the parent's place), maximize, move the focus, set a split's share. Each pane has its own view:
  its route and its view state (`ViewState`: the rows selected, the lens, the overlays, the folds
  open, the detail). The focused pane's lives in `State`'s fields, the others' in the layout, and
  surfaces read them through `State::level`, `repo`, `selected`, `is_open`, `lens` and the like,
  so each pane draws its own view at its own width (`ui::drawing_pane`), the rows of a long list
  too (`ui::vlist`). A split copies the view; then the two diverge. Moving the focus replaces the
  address; only opening something pushes one, so Back walks navigation. In a split, a tablet's
  detail stays inside its pane: the window has at most one modal side sheet. A phone shows the
  focused pane alone, and offers no split. Pane actions (`PANE_ACTIONS`) are the app's own, in
  the palette and the keymap, never in `mek_ux::ACTIONS`. Cmd-D, Shift-Cmd-D and Cmd-W split
  and close as in a terminal (owner, 2026-12-18; Ctrl off macOS), and Cmd-W on the last pane
  closes the window. The rest are one prefix, Cmd-\ (Ctrl-\ off macOS), then a plain key, so
  none is a browser's or a desktop's. A browser tab keeps Cmd-W and doesn't pass it to the page
  (outside an installed app window), so the three also have a chord under the prefix. The
  chord, the palette and the pane's header close a pane but never the window, and on the web
  Cmd-W on the last pane does nothing, since the window is the page. Off macOS, Ctrl-D and
  Ctrl-W reach the keymap even while a text field has focus:

  | Keys | Action |
  | --- | --- |
  | Cmd-D, or Cmd-\ then → | Split right |
  | Shift-Cmd-D, or Cmd-\ then ↓ | Split down |
  | Cmd-\ then F | Maximize or restore the pane |
  | Cmd-W, or Cmd-\ then X | Close the pane (the window, if it is the last) |
  | Cmd-\ then N | Next pane |
  | Cmd-\ then P | Previous pane |
- `src/org.rs`: organization > directory > repository. Directories are optional and nest; a
  value resolves org, then each directory, then the repository. Each person chooses whether to
  move between repositories by directory or by search alone.
- `src/ui.rs`: the look and every layout rule, written once: a 4-point spacing scale (`sp`), four
  type sizes (12, 14, 16, 20), one filled `Btn::Primary` per screen (a test counts them), lists
  that show what fits the window's height (`budget`; three on a phone) and fold the rest,
  a center column capped at 720 points with a detail pane beside it on a desktop, `more` for what is a tap away, `sparkline` for trends, and the forms (phone under 600, tablet
  to 1024, small desktop to 1280, wide), `split` for a main and a side column, `cells` (stacked
  rows on a phone), `wide` (code and diffs scroll sideways in their own box), and `hit` (44-point
  targets on a phone).
- `src/activity.rs`: one model of activity. These are Program Status Protocol records: a path id,
  an app, five states, a kind when blocked, and plain-text title and message. The path is the fold.
- `src/live.rs`: the one live model. A `Source` (today mek-fake's twin, later the server's push)
  streams activity records and clears into a `Feed`; every surface renders from it. Pulled a few
  times a second while the page is visible, never while it is hidden.
- `src/twin.rs`: the source until the server pushes. mek-fake's seeded digital twin of the forge,
  one solo developer's tenant, as the status records the server will send, each under its
  repository. The first pull brings the three hours you were away; then the twin moves 30 times
  faster than the screen, at most 2,000 events a pull, so a long hidden tab catches up over a few
  pulls. A red main that waits on you is a `blocked` record, found through the repository the
  inbox item names, whose message is the first line that fails on main; a red run's message is its
  first error. Merged changes leave with their runs after an hour of the twin's time. main's health
  is the share of repositories whose main is green.
- `src/fold.rs`: attention is the budget. Each list starts folded to what needs action, and the
  rest goes into "N more" lines, which open in place. These are pure functions; they stand in for tot.
- `src/delight.rs`: the only motion. Everything else changes in the next frame, with no tween or
  fade. The root sets instant changes, entrances and hover. Five moments get about half a second
  of a check and a soft glow: a merge, main green again, the inbox at zero, the first green run
  and a limit raised. A click dismisses one, and Reduce Motion turns them off. A source scan in
  `src/tests.rs` keeps motion out of every other file.
- First visits cost what second ones do. Once the inbox is up, every other chunk loads, and idle
  turns lay out one surface's text ahead (`Tx::prepare_text`).
- `src/surfaces/<chunk>.rs`: one surface per chunk, with fictional sample data.
- `src/first_frame.rs`, `web/`: the first paint ("First load" below).

## Build

Rust 1.100.1, the root `rust-toolchain.toml` version, because `mek-ux` declares
`rust-version = "1.100"`.

```bash
cd app
cargo test                 # headless: each surface at 360×740, 768×1024, 1024×700 and 1440×900
cargo run                  # desktop
cargo build --release      # desktop, no `tooling` feature
```

The web build uses Rune's `scripts/web-build.sh` from a checkout of the pinned revision. It needs
the `wasm32-unknown-unknown` target, `wasm-bindgen-cli` 0.2.129, Python 3.11 or newer, and the
`rune` CLI (`cargo build -p rune-cli --release` in that checkout, passed as `RUNE_CLI`):

```bash
cd app
RUNE_CLI=<rune>/target/release/rune <rune>/scripts/web-build.sh mek-app --split --dual-gpu --webgl-lto fat --out target/web
```

`--dual-gpu` writes `loader.js`, which picks WebGPU (`app_bg.wasm`) or the fallback variant
(`app-webgl_bg.wasm`). It compiles the app twice, once per variant: `--webgl-lto fat` gives the second the
same profile as the first, so Cargo compiles 2 units again, `rune` and the app, not all 101 (the default,
thin LTO for the fallback, recompiles every one; docs/hosting.md, "The web app's build"). Add `?renderer=webgl` to the page's address to force the fallback. At this
Rune revision the WebGL2 backend is retired, so a browser without WebGPU draws on the CPU canvas
(`CpuFirst::Auto`). It still draws.

Then finish it for the first load (next section): export the first frame, light and dark, from a
debug desktop build (its dependencies at opt-level 0: the HTML is the same byte for byte, and a cold
build takes 43% of the time), and fill the page and the compressed copies (`web/finish.py` needs
Python's `brotli`, Debian's `python3-brotli`):

```bash
for theme in light dark; do
  cargo run --config 'profile.dev.package."*".opt-level=0' -- --scene live --html target/first-$theme.html --theme $theme --html-widths 360,768,1024,1440 --html-template web/first-frame.html
done
python3 web/finish.py target/web --first-light target/first-light.html --first-dark target/first-dark.html
```

`mek serve --app-dir app/target/web` serves the build under `/app/`. `ci/Dockerfile` does all of this
for the deployed image.

## What it shows

On the web, `/app/` shows the server's own records (`src/real.rs`): repositories, a repository's
runs, a run's jobs and a job's log, its pull requests, issues and milestones, read from `/api/app/` (`mek_ux::wire`), which answers only an
admin signed in through Cloudflare Access (docs/access.md). It reads when a screen opens or a button
is pressed, never on a timer. From a repository's runs, "Code" reads its code from mek's git mirror
(`src/real/code.rs`): the branches and tags, one directory, one file and a ref's commits, a page at a time.
A file's lines are virtual rows, plain monospace with no highlighting (`rune-highlights` would need its
own module and worker beside the build), lines over 2,000 characters cut, and a binary file or one mek
doesn't send says so. An address keeps the ref and the path in its query (`/app/o/r/file?ref=…&path=…`),
so any name survives a reload. These read what `mek code view` would, which isn't served yet; `mek` has
no command that lists branches, tags or commits.

"Pull requests" (`src/real/pulls.rs`) lists the open ones or the closed and merged ones, a page at a time
(a row that GitHub's numbered pages repeat is shown once), one pull request (author and whether a bot,
branches, draft, conflicts, counts and its description as text, without the Markdown marks that
`src/marks.rs` knows) and the checks on its head: mek's runs, which lead to the run's screen, and GitHub's
other checks, each a link to its page only when that is an `https://` address. While GitHub's hourly budget
is kept for checks, the screen says when to try again. Their addresses are `/app/o/r/pulls`
(`?state=closed`), `/pulls/7` and `/pulls/7/checks`. These read what `mek pr list`, `pr view` and
`pr checks` are for; `mek` serves only `pr checks` today, and `pr list` has no way to ask for the closed
ones. From a pull request, "Files" lists the files it changes, a page at a time; a file opens its diff
(`src/real/diff.rs`): one column with the old and the new line numbers, added and removed lines colored, and
each review thread under the last line it is on (above the hunks when it is on the whole file, outdated, or on
a line they don't show). "Conversation" has the comments and reviews, oldest first, as text without the
Markdown marks. Both are virtual rows, so only those in view are built. A list or a diff of another head than
the one last read says the pull request moved and offers to refresh. Their addresses are `/pulls/7/files`,
`/pulls/7/diff?path=…&page=…` and `/pulls/7/conversation`; `mek` has no command for these. "Stack"
(`src/real/stack.rs`, `/pulls/7/stack`) lists the layers of the stack it is in, as `mek pr stack` does, and lands them.

"Issues" (`src/real/issues.rs`) lists the open or the closed ones from mek's copy, a page at a time, and shows one: who
wrote it and what they are to the repository, labels, milestone, what blocks it, its decisions and its description as
text. A line above says when the copy is unfinished or may be behind GitHub, and why. Comments aren't kept: a link opens
the issue on GitHub. "Milestones" lists them from GitHub, the least done first, each with its closed share and when it is
due; one shows its issues. Their addresses are `/app/o/r/issues` (`?state=closed`), `/issues/7`, `/milestones` and
`/milestones/7`. These only read, as `mek issue list`, `issue view` and `milestone list` will.
Issues and pull requests here are GitHub's, so issue 12 is shown as `gh-12`: plain numbers are for mek's own issues.

A pull request, its diff and its conversation also act on GitHub as the person looking (`src/real/act.rs`,
docs/access.md, "Acting as yourself"): who is signed in to GitHub, with "Sign in" and "Sign out"; a comment,
approve, request changes or a review comment; a reply in a thread and a comment on one line of a diff (a press on
its numbers); merge, close and reopen; landing a stack. Merge, land and close are asked a second time, naming the pull
requests, the base branch and the way. A review, a line comment and a merge name the head on screen, and a merge the base too; a landing
names every layer's head and the branch. A write
is sent once, and after an answer that doesn't say whether it happened the pull request takes no other until the
screen that would show it is read again. No press leaves the focus on a button that sends. While signing in is off
none of this is shown. The line numbers that start a comment are 20 points tall, under the 44 of other targets on a phone.

The commands these stand for, where `mek` has one in its table (none is served yet):

| Control | Command | Missing |
| --- | --- | --- |
| Approve | `mek review approve` | it approves a scope, the button the pull request |
| Comment on a line | `mek review comment` | it takes a scope, not a line |
| Merge | `mek pr merge` | it queues an approved, green change and takes no method; the button merges now |
| Land | `mek pr land` | |
| Close | `mek pr close` | |
| Reopen, comment, request changes, review comment, reply | none | no `mek pr reopen`, `pr comment` or `review` verbs for them |
| Sign in to GitHub, sign out | none | `mek auth` signs in to mek, not to GitHub |
The other surfaces show sample data and say so: they are at
`/app/?sample`, and are all the desktop app shows until it can sign in.

## First load

The page never says "Loading" (owner, 2026-12-19): its first paint is the app.

- `web/index.html` is mek's page, which `web/finish.py` fills. Before any wasm arrives it draws a
  frame of the app as plain HTML and CSS. At `/app/` that is the repositories while they load, laid
  out by the desktop build without a GPU (Rune's `--scene live --html`) at 360, 768, 1024 and 1440
  points, in the theme the browser asks for. On a sample screen (`?sample`) it is the view this
  browser last left at that address, if any (`src/first_frame.rs`: kept in `localStorage` when the
  page is hidden or left, one view, at most 384 KiB, never a split, a sheet or the palette, and
  nothing read from the server). Rune swaps it for the live app at its first frame.
- The same script starts every download the app needs at once: main's wasm of the variant
  `loader.js` will pick (WebGPU when `navigator.gpu` is there), its JS, the chunk loader, the
  manifest, `shared` and the chunk of a kept view. Without it they waited on the loader's GPU
  probe and then on each other.
- `mek serve` sends a Brotli copy (quality 11) of every wasm, script, manifest and font to a
  browser that takes it, and gzip (level 9) to one that only takes gzip. Before, it gzipped each
  response itself at the default level. An address that carries its hash (`?v=`, or a chunk's
  name) is cached for good.
- A surface whose chunk is still on its way shows its title and the shape of its rows.

Tried and not taken, measured on 2026-12-19 in a 4-vCPU cloud container (shared, so its times are
rough): binaryen's `wasm-opt` (version 126) at `-Oz` makes `main` smaller raw (11.8 MB) and larger
in Brotli (3.93 MB against 3.78 MB), and `--opt-by brotli` keeps `main` as it is; Rune's nightly
`--build-std` saves 3% of Brotli (3.67 MB) at the cost of a nightly toolchain and every panic's
message. `main` is Rune's runtime: a smaller first download needs a smaller Rune.

## Measured

All of these were measured on 2026-12-17 on an Apple M3 Max, with no `wasm-opt` installed.

| What | Command | Result |
| --- | --- | --- |
| Web split build, both variants | `web-build.sh mek-app --split --dual-gpu --out target/web` (warm cache) | 129 s |
| `main`, WebGPU | same | 12,812,326 B raw, 4,970,465 gzip, 3,654,960 Brotli |
| `main`, WebGL fallback | same | 12,823,186 B raw, 4,976,022 gzip, 3,658,255 Brotli |
| `shared` | same | 115,822 B raw, 31,375 Brotli |
| Largest surface chunk (inbox) | same | 56,211 B raw, 15,081 Brotli |
| Smallest surface chunk (settings) | same | 8,179 B raw, 3,018 Brotli |
| Rune's own `examples/web-split`, `main` | `web-build.sh web-split --split` in the Rune checkout | 18,787,505 B raw, 5,132,278 Brotli |
| Desktop release build | `cargo build --release` (warm dependencies) | 109 s; binary 44,626,496 B |

Measured on 2026-12-19 in a 4-vCPU cloud container (a shared machine), with headless Chromium
(Playwright) on `mek serve` (release) at `127.0.0.1`, the network emulated by Chrome at a 40 ms round
trip, caches off, `?renderer=webgl` so both pages take the same variant; median of 3 runs each.
"Before" is main at 6eac31b; "after" is this page, the compressed copies and the snapshot feature
(`headless`, which adds 118 KB of Brotli to `main`).

| What | Before | After |
| --- | --- | --- |
| First paint | 64 ms, "Loading…" | 100 ms, the Inbox |
| Rune's first frame, 40 Mbit/s | 1,708 ms | 1,515 ms |
| Rune's first frame, 10 Mbit/s | 4,929 ms | 4,154 ms |
| Bytes sent by then (first frame + 1.5 s) | 6,126,422 B | 4,694,848 B |
| `main`, WebGPU | 13,276,924 B raw, 5,144,672 gzip, 3,777,744 Brotli | 13,650,044 B raw, 3,896,528 Brotli |
| Frames that show the Inbox's placeholder after Rune's first frame, 40 and 10 Mbit/s | not measured | 4 and 4 |

Rune's `scripts/check-web-split.mjs` (`verifySplitBuild`) passes on the folder's structure, with
all 13 chunks, `shared`, the manifest and the hashes. It fails the size ceilings of 4 MiB raw and
1,200 KiB Brotli for `main`. The size report (`--size-report`) shows `main` is Rune: `rune_runtime`
is 31.7% of code, `rune_text` 10.2%, and Rune crates take about 80% overall. The app's own code is in
the chunks. Rune's own split example is larger, at 18.8 MB, so the ceiling is below Rune's floor at
this revision without `wasm-opt`.
