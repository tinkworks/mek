# Runners: machines you keep yourself

A runner is a computer you own, such as your Mac, that runs mek's jobs for your repositories (#231).
Fly has no macOS, no Windows and no nested KVM; a runner fills those gaps at no cost to mek's monthly limit.

## How it works

- **Pull, not push.** `mek runner run` holds one outgoing HTTPS request open, `POST /runner/claim`, and
  mek answers it with a job when one is queued for the runner's tenant. mek never connects to your
  network. A claim is held up to 25 s, less than the server's request timeout (8 s on mek's default of
  10 s), so an idle runner costs mek one small request every 8 s and no database query.
- **One protocol.** A claimed job is an id and an environment (`MEK_URL`, `MEK_JOB_TOKEN`). The runner
  runs `mek job` with them, the same program a Fly machine runs: it reads the spec, fetches the source,
  runs `prepare` with the network, the command without it, sends the log and one report
  (`mek_machines::job`).
- **In mek.** `mek_machines::runner::RunnerProvider` is a `Provider` like Fly's. `start` queues the
  job and is refused when none of the tenant's runners has claimed in the last 90 s, so a sleeping Mac
  costs a job no time: the dispatcher answers at once. Its cost is always zero (`Size::OWN`).

A pipeline asks for one with `test({ on: "mac" })` (machines.md). `mek serve` offers it when it has
the runners (`MEK_RUNNER_SECRET`, `MEK_RUNNERS`), the job routes (`MEK_MACHINE_SECRET`) and an address
runners reach it at (`MEK_MACHINE_URL`, else the Fly app's, else `MEK_PUBLIC_URL`: not the public
address first, which Cloudflare Access answers with a redirect to its sign-in).

## What keeps a job in

- **Whose code.** `--repo OWNER/NAME`, repeated. The runner reads the spec before it starts anything
  and reports a job from any other repository as broken. mek already never gives a fork a machine.
- **Which user.** With `--user-prefix _mekjob`, slot `n` runs as the user `_mekjob<n>` through
  `sudo -n`, so a job can't read your files or another slot's.
- **No network.** On macOS, `mek job` runs the command as the slot's user in the group `_meknonet`
  (`sudo -g`), and a pf rule the setup script loads at every boot drops what that group's sockets send
  anywhere but loopback. Unix sockets, Mach and XPC services, the simulator's included, are not network
  and stay reachable. Fetching the source and a fetch phase come before, in the user's own group, with
  the network. `sandbox-exec` did this before (2026-12-19): no profile of it, not even `(allow default)`,
  lets a setuid binary such as `/bin/ps` run, and simee's tests call it.
- **You first.** While the 1-minute load per CPU is above `--max-load` (0.7 by default), the runner asks
  for nothing new and mek keeps the job queued.

A slot keeps `<root>/<n>/cache` between jobs: its `RUSTUP_HOME`, `CARGO_HOME` (with `cargo/bin` first on
`PATH`) and `CARGO_TARGET_DIR` are there, so the Mac builds warm as its self-hosted GitHub runner does and
a slot's user needs nothing from your home. Only your repositories' jobs write it. Xcode is the system's
(`DEVELOPER_DIR` passes through).

## Setting up a Mac

Once, as yourself, after installing `mek` at `/usr/local/bin/mek`. `cargo install` builds with your
default toolchain, not the one `rust-toolchain.toml` pins, so name it:

```bash
rustup toolchain install 1.100.1 --profile minimal
cargo +1.100.1 install --locked --git https://github.com/tinkworks/mek mek
sudo install -m 755 ~/.cargo/bin/mek /usr/local/bin/mek
```

Then:

```bash
scripts/mac-runner-setup.sh 1   # the number of slots
```

[scripts/mac-runner-setup.sh](../scripts/mac-runner-setup.sh) makes, per slot `n`, a hidden user
`_mekjob<n>` with no login shell and a random password nobody keeps, its directory `/var/mek/<n>` (mode
700), and in its cache its own rustup (no toolchain yet: a job's `rustup show` installs the one the
repository pins, once per slot) and cargo-nextest. Once for all slots: the group `_meknonet`, the pf rule
`/etc/pf.anchors/mek` (loaded under Apple's `com.apple/` anchor, so `/etc/pf.conf` is untouched, and again at
every boot by the launch daemon `dev.mek.pf`), and sudoers lines, checked with `visudo`, that let you run
`/usr/local/bin/mek job` as those users and nothing else, and let each of them run as itself in
`_meknonet`. It ends by checking that a slot's user in that group can't reach the internet. Running it
again changes nothing that is already set.

mek's operator names the runner in `MEK_RUNNERS` (`name=tenant`, comma-separated) and sets
`MEK_RUNNER_SECRET` (32 characters or more). The runner's token is printed once with
`mek runner token <name>` where that secret is, and kept in your Keychain:

```bash
security add-generic-password -s mek-runner -a <name> -w   # paste the token at the prompt
scripts/mac-runner-agent.sh <name> <owner>/<repo>
```

[scripts/mac-runner-agent.sh](../scripts/mac-runner-agent.sh) installs a launchd agent in your login
session (`dev.mek.runner`) that starts `mek runner run` at login and again whenever it exits, logging to
`~/Library/Logs/mek-runner.log`; `--remove` takes it away. To try it in a terminal instead:
`mek runner run --name <name> --repo <owner>/<repo> --user-prefix _mekjob --root /var/mek`.

## Not yet

- A job killed by mek (`stop`) gets SIGTERM through `sudo`; a child that ignores it can outlive the job.
- The source is GitHub's tarball, with no `.git`, until mek serves clones (#185).
- Windows and KVM hosts are the same runner once the Mac works (#166).
