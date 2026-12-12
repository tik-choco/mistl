# Web Hosting playtest on separate PCs

This guide checks the whole [Web Hosting](web.md) flow with real people on real
machines. A publisher shares a small game. A first player installs it. The
publisher goes offline, a second player gets the game from the first player, and
then plays it again with the network off.

The example game is [Lantern Paths](../examples/lantern-paths/README.md)
(`examples/lantern-paths/site`, 4 files, about 20 KB). It needs no other
servers and saves its progress in the browser, so a return visit shows where
you left off.

For an automated run of the same flow on one machine, see
[Automated check on one machine](#automated-check-on-one-machine). Results from
one machine are not a substitute for this guide: they share one network and one
clock.

## Roles

| Role | Machine | Does |
| --- | --- | --- |
| Publisher | PC A | Publishes the game, then stops mistl |
| Player 1 | PC B | First to play; keeps mistl running so others can get the game |
| Player 2 | PC C | Plays after A has stopped, then plays again offline |

Use three PCs. If you can, put A, B and C on different connections (for example
home fiber, an office network and phone tethering). Agree on a way to pass the
Play URL from A to B and C, such as a chat message.

## Privacy

- Opening a site sends its id to the `mistl-web-v1` room, so peers in that room
  can see which sites you open.
- While mistl is in that room (the default), it serves the blocks of sites you
  published or installed. Other rooms mistl joins are not limited this way; see
  [Public sites and personal data](web.md#public-sites-and-personal-data).
- To stay out of the room, set `[web] enabled = false`. You cannot take part in
  this test with that setting.

## What to record

Each person keeps one record. Use local clock times (`HH:MM:SS`).

Record once:

| Item | Example |
| --- | --- |
| Date | 2026-12-08 |
| Role | Player 1 (PC B) |
| OS and version | Windows 11 24H2 / macOS 15.2 / Ubuntu 24.04 |
| Browser and version | Firefox 133 |
| Connection type | home fiber over Wi-Fi / office wired LAN / phone tethering (5G) |
| mistl version | output of `mistl --version` |

Then, for every step you take part in:

| Step | Start | End | Result | Notes |
| --- | --- | --- | --- | --- |
| 3. First play: confirmation page shown | 20:01:05 | 20:01:41 | ok | |
| 3. First play: game shown after Trust | 20:01:50 | 20:01:58 | ok | |

- **Result** is `ok`, or `stopped here` for the step where things stopped.
  Record failed runs too, and do not redo a failed step before writing it down.
- **Notes** holds what the screen or the command said, word for word, with
  personal details removed.

Do not record names, e-mail addresses, DIDs, Room IDs, IP addresses, the Play URL
or the site id. Pass the Play URL to the other testers directly; it does not
belong in the record.

## Steps

### 1. Install (A, B, C)

Install mistl from a release as described in the [README](../README.md), and
start it once (run `mistl`, or use the tray icon).

- **Check:** `mistl --version` prints a version. `mistl web status` shows
  `Web hosting: enabled` and an `Index:` address.
- **If it fails:** if the status says `disabled`, turn it on with
  `mistl config set web.enabled true`. Note the exact error message.

### 2. Network on (A, B, C)

```sh
mistl network on
```

mistl restarts itself with the network on.

- **Check:** after a few seconds, `mistl network status` shows `"state": "on"`
  and `mistl web status` shows `Network: on (room joined)`.
- **If it fails:** if the state stays `restarting` for more than a minute, run
  `mistl daemon status` and note what it says. If `(room joined)` is missing,
  wait 30 seconds and check again. Note whether the network blocks outgoing
  connections (some office or school networks do).

### 3. Publish (A)

Get the `examples/lantern-paths/site` folder (clone the repository or copy the
folder), then run:

```sh
mistl upload examples/lantern-paths/site
```

```
Uploaded lantern-paths (4 files, …), version …
Play:  http://<site>.localhost:<port>/
GDM World: use this URL as the work's URL.
```

- **Check:** the output has no `Not announced (network off)` line.
  `mistl web ls` lists `lantern-paths` as `own`. Opening the Play URL on A shows
  the game.
- Send the Play URL to B and C.
- **If it fails:** `Not announced` means the network was off. Run
  `mistl network on`, then publish again. Publishing the same folder again
  updates the same site, with the same URL.

### 4. First play (B)

Open the game. `mistl web open` works even when your gateway port differs from
the one in A's URL:

```sh
mistl web open "<Play URL>"
```

1. **Looking for this site…** appears while mistl asks peers for the site's
   signed record. It retries every 5 seconds. Record when you opened the URL.
2. **Open this site?** shows the name (`lantern-paths`), the publisher, the size
   and the date. Record when this page appeared. Ask A to read out the last six
   characters of the `did` shown by `mistl web ls --json` on A, and check that
   they match the publisher shown here.
3. Choose **Trust and open**, and leave **Always trust this publisher**
   unticked. Record the time.
4. **Installing** shows progress, and then the game opens. Record when the game
   appeared.
5. Clear level 1, then turn a few tiles on level 2 and stop there.

- **Check:** `mistl web ls` on B lists `lantern-paths` as `installed`.
- **If it stops:**
  - It stays on **Looking for this site…** for more than 3 minutes: check that
    A still shows `Network: on (room joined)`. Note whether the page says that
    the mistl network is off.
  - The browser cannot reach a `….localhost` address: use `mistl web open`, or
    try another browser, and note which browser failed.
  - **The download failed**: note the message, then choose **Retry** once. If
    the retry works, record both the failure and the retry.

Keep mistl running on B, with the network on, until step 6 is done.

### 5. Stop the publisher (A)

```sh
mistl daemon stop
```

- **Check:** `mistl daemon status` reports that the daemon is not running, and
  the tray icon is gone. Record the time.
- Until step 6 is done, do not run any other `mistl` command on A. Most
  commands start the daemon again. `mistl daemon status` is safe to run.

### 6. Get the game from another peer (C)

A is stopped now, so C can only get the game from B.

1. Open the Play URL with `mistl web open "<Play URL>"`, as in step 4.
2. Record when **Open this site?** appears, choose **Trust and open**, and
   record when the game appears.
3. Clear level 1, then turn a few tiles on level 2 and stop there.

- **Check:** when C's game has opened, A runs `mistl daemon status` and it
  still reports the daemon as not running. Record that A was stopped.
- **If it stops:** if it stays on **Looking for this site…**, check that B is
  running with `Network: on (room joined)`. If the install stalls, check that B
  is still online and note the progress shown.

### 7. Play again offline (C)

```sh
mistl network off
```

mistl restarts with the network off. To be sure, you can also disconnect from
Wi-Fi or unplug the cable. Note which you did.

- **Check:** `mistl web status` shows `Network: off`.
- Open the game again (`mistl web open "<Play URL>"`, or reload the tab). Record
  the time until the game is shown.
- **Check:** the game opens without the confirmation or install pages. The line
  under the title says **Welcome back. You are on level 2 (… moves so far)**
  (in a Japanese browser: **おかえりなさい。レベル 2 の続きからです**), and the
  tiles are where you left them.
- **If it stops:**
  - **Looking for this site…** means the install in step 6 did not finish.
    Check `mistl web ls`.
  - **File unavailable** means part of the local copy is missing. Note it; the
    page suggests `mistl web install` to repair it.
  - If the game opens but starts from level 1, note the browser. Private
    windows and some privacy settings clear site storage.

### 8. Wrap up

- C: `mistl network on` to turn the network back on.
- A: start mistl again (run `mistl`).
- Anyone: remove the game with `mistl web rm "<Play URL>"`.

Collect the records. Keep the results from separate PCs and networks apart from
the automated single-machine results below.

## Automated check on one machine

`scripts/test-web-host-e2e.mjs` runs the same flow with three isolated mistl
instances (A, B, C) on one machine:

```sh
cargo build
node scripts/test-web-host-e2e.mjs --runs 3 --out web-e2e.json
```

- Each instance has its own temporary state, identity and gateway port. Your
  installed mistl and its settings are left alone. The script stops only the
  daemons it started, and removes only its own temporary directory.
- B and C confirm through the gateway's own **Open this site?** form, so
  consent is not skipped.
- The JSON report has, for every run, each stage's result and duration, and for
  each player the time until the signed record arrived (`record_ms`), until the
  install finished (`install_ms`) and until the game page was first served
  (`first_response_ms`). Failed runs stay in the report, with the stage where
  they stopped. Addresses and login tokens are removed from error messages.
- The instances still find each other through the normal signaling path, so the
  machine needs network access.

`node scripts/test-web-host-e2e-report.mjs` checks the report logic offline.
