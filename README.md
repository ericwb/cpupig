# 🐷 cpupig

A small CPU-usage CLI, the sibling of [mempig](https://github.com/ericwb/mempig) and [diskpig](https://github.com/ericwb/diskpig). It shows how busy your CPU is and which processes are the pigs, and it can kill them.

```
🐷 cpupig  v0.1.0

  CPU     ████████████████████████████▍·····················  57%  of 12 cores
          user 32%  ·  system 25%  ·  load 5.91 5.44 5.42

  The pigs  (top 4 processes, 522% of a core, 532 processes total)

    #     PID      CPU    TIME                        NAME
    1   20427   199.8%      8s  ████████████████████  python3 🐷🐷🐷
    2    1263   141.5%  21m23s  ██████████████▎·····  sublime_text 🐷🐷
    3   20426    99.9%      4s  █████████▉··········  yes 🐷🐷
    4   89378    80.7%   5h02m  ████████············  plugin-container 🐷
```

It's a single native Rust binary for macOS and Linux.

## Install

**macOS**, with [Homebrew](https://brew.sh):

```sh
brew install ericwb/tap/cpupig
```

Upgrade later with `brew upgrade cpupig`. (This also works with Homebrew on Linux.)

**Linux** (or macOS without Homebrew): prebuilt binaries for Linux (x86_64, ARM64) and macOS (Intel, Apple Silicon) are attached to each [release](https://github.com/ericwb/cpupig/releases):

```sh
tar -xzf cpupig-*.tar.gz && cp cpupig-*/cpupig ~/.local/bin/
```

The macOS binaries aren't notarized. If Gatekeeper blocks one, run `xattr -d com.apple.quarantine cpupig`.

Or build from source:

```sh
cargo install --path .        # puts cpupig in ~/.cargo/bin
# or build and copy it yourself:
cargo build --release && cp target/release/cpupig ~/.local/bin/
```

## Usage

| Command | What it does |
|---|---|
| `cpupig` | CPU summary and the top 10 pigs, measured over one second |
| `cpupig -n 25` | Show the top 25 |
| `cpupig -g` | Group by app, so all Chrome helpers count as one |
| `cpupig -c` | Also show how busy each core is |
| `cpupig -t` | Rank by total CPU time used, to find pigs that are quiet right now |
| `cpupig -s 10` | Measure over 10 seconds, for a steadier reading |
| `cpupig -u` | Show only your own processes |
| `cpupig -f node` | Show only processes whose name contains the text (case-insensitive) |
| `cpupig -w` / `-w 5` | Watch mode, refreshing every 2s (or every N seconds) |
| `cpupig kill 1234` | Kill by PID with SIGTERM (asks first) |
| `cpupig kill Slack -9 -y` | SIGKILL every Slack process without asking |

A process's CPU is a percentage of one core, as in `top`, so two busy cores show as 200%. The bar at the top is the whole machine.

Pig snouts mark heavy hitters: 🐷 at half a core or more, 🐷🐷 at about one core, 🐷🐷🐷 at about two. A process stuck in a loop on one core is a pig however many cores you have.

On macOS, ordinary users can't read the stats of other users' processes (for example WindowServer). cpupig hides them, says how many it hid and about how much CPU they used, and shows them when run with `sudo cpupig`.

Set `NO_COLOR` or pass `--no-color` to turn off colors.

Run `cpupig --help` for the full reference, or `man cpupig` if you installed with Homebrew. The man pages are also in [`man/`](man/).
