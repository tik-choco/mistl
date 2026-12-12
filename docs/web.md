# Web sites and games (`mistl upload`, `mistl web`)

Publish a static Web App or Web Game from a folder. Anyone running mistl can open it at
`http://<site>.localhost:6490/`. Their own mistl fetches the files from peers, verifies
them, and serves them on loopback only. Nothing is reachable from outside the machine,
and there is no server to run.

## Publish

```sh
mistl upload ./dist
```

```
Uploaded my-game (42 files, 38.2 MiB), version 1764300000000
Play:  http://k5q2…7a.localhost:6490/
GDM World: use this URL as the work's URL.
```

- The folder must contain `index.html` (or pass `--entry <file>`).
- The site name defaults to the folder name, or to its parent's name for `dist`, `build`,
  `out`, `public`, `www`, `site` and `html`. Override it with `--name my-game`. Names are
  lowercase letters, digits and `-`, up to 48 characters.
- Run the same command again to publish an update. The site id comes from your mistl
  identity and the name, so the URL and the players' save data (localStorage, IndexedDB)
  stay the same across versions.
- `--spa` serves the entry file for unknown paths without an extension (client-side
  routing).
- `--coi` sends `Cross-Origin-Opener-Policy` / `Cross-Origin-Embedder-Policy`. Pages need
  them for `SharedArrayBuffer`, as in Godot 4 web exports and threaded Unity builds. It is
  turned on automatically when the folder contains a `.pck` and a `.wasm` file. Turn it off
  with `--no-coi`.
- Files ending in `.br` / `.gz` are served with `Content-Encoding: br` / `gzip` and the
  type of the inner extension, as Unity's compressed builds expect.
- `--dry-run` lists what would be uploaded without storing anything.
- Dotfiles and dot-folders are skipped (except `.well-known`). Symbolic links are never
  followed.

Limits: 20,000 files, 512 MiB per file, 2 GiB per site (`[web] max_site_bytes`). Upload
reads one file at a time into memory.

### Publish from the dashboard

Open the dashboard (`mistl ui`, or the tray icon), choose **Hosting → Web Apps**, and drop the build
folder onto the page (or pick it with **Choose folder**). The page shows the file count,
the size and any skipped dotfiles. Check the name, entry file, SPA and COI options (COI
defaults to auto), then choose **Publish**. When the upload finishes, the page shows the
Play URL with **Open** and **Copy**. The **Sites** list below shows every known site with
its install progress, and lets you trust, untrust or remove it.

- The dropped folder itself is the site root: `dist/index.html` is published as
  `index.html`. Browsers do not reveal the folder's parent, so for a folder named `dist`,
  `build` and so on, type the name yourself.
- Publishing again with the same name updates the same site (same URL, saves kept).
- The same rules and limits apply as for `mistl upload`. The browser sends files one by
  one (up to 3 at a time) into `<data_dir>/web/staging/`, and mistl publishes them from
  there and then deletes the staged copy. Cancel deletes it as well, and so does an upload
  left idle for 30 minutes.
- Publishing works only in a dashboard opened on this machine, not over the LAN or a
  tunnel, the same as `web.publish`.

Your mistl keeps every file of a published site pinned and serves it to peers. Players
who installed the site serve it too, so it stays available while you are offline as long
as one of them is online.

## Play

Open the site URL in a browser on a machine with mistl running and the network on
(`mistl network on`).

1. The first time, mistl asks peers for the site's signed record.
2. A confirmation page (**Open this site?**) shows the site name, the publisher's DID,
   the size and the date. Choose **Trust and open**. Optionally, tick **Always trust
   this publisher** so that their other sites open without asking.
3. mistl downloads and pins every file, showing progress. Then the site opens. After that
   it works offline.

The port in a shared URL is the publisher's gateway port. If yours differs
(`mistl web status`), run `mistl web open <URL>`, which opens the site on your own
gateway.

Updates by the same publisher install in the background. Each update switches over only
once it is complete.

Builds intended for a sub-path (for example, Vite's `base: '/worlds/'`) also work
without republishing. The receiving gateway inspects the installed entry HTML
(up to 2 MiB) for root-absolute `src` and `href` references. Missing references
that match files after stripping a common prefix reveal the deployment path,
provided that the prefix is unambiguous and does not overlap an existing
directory. The gateway redirects document requests at the site root to that
prefix and serves files there, while keeping the original root file URLs
working. Ambiguous or unavailable entry HTML leaves the usual root behavior
unchanged.

```sh
mistl web ls                     # known sites: installed, trusted, size, progress
mistl web install <site> --trust # download in advance (site id or URL)
mistl web open <site>            # open in the browser
mistl web url <site>             # print the URL
mistl web trust <site|did>       # trust a site or a publisher
mistl web untrust <site|did>
mistl web rm <site>              # remove it and free its storage
mistl web status                 # gateway address, network, room
```

`http://localhost:6490/` lists the installed sites.

### Try the whole flow

[`examples/lantern-paths`](../examples/lantern-paths/README.md) is a small game to
publish. [Web Hosting playtest](web-playtest.md) walks through the whole flow on
separate PCs: publish, first play, the publisher going offline, a second player
getting the game from the first, and an offline return visit. It also lists what
to record, and covers the automated single-machine check
(`scripts/test-web-host-e2e.mjs`).

## Security model

- **The gateway is loopback only.** `[web] listen` must be a loopback address. Requests
  must name `<site>.localhost:<port>` (or `localhost:<port>`) in the `Host` header, which
  defeats DNS rebinding.
- **One origin per site.** Each site runs on its own origin, so sites cannot read each
  other's storage. They cannot read the dashboard either, which uses a different host and
  port and a `SameSite=Strict` cookie. The gateway never sets or reads cookies and exposes
  no mistl API. Sites cannot call the local AI API unless you add their origin to
  `ai.api_allowed_origins`.
- **Authenticity.** A site record is signed by the publisher's `did:key`. The site id is
  derived from that DID and the name, so nobody else can publish under it. Older versions
  are refused. Every file is verified by its content address.
- **Consent.** A site runs only after you confirm it, or after you trust its publisher.
  Nothing is downloaded before that. The confirmation form needs a one-time token and a
  same-origin request.
- **Browser permissions.** Camera, microphone, geolocation, USB, serial, HID, Bluetooth,
  payment and screen capture are disabled by `Permissions-Policy`. Pages served by mistl
  itself cannot be framed.
- **Privacy.** Asking for a site broadcasts its id in the `mistl-web-v1` room, so peers
  there can see which sites you open. Set `[web] enabled = false` to stay out of this
  room (it is joined by default).
- **What peers can fetch.** In `mistl-web-v1`, mistl serves blocks from its store only if
  they belong to a site you published or installed, including up to 8 earlier versions.
  This limit applies to that room only. See
  [Public sites and personal data](#public-sites-and-personal-data).

A trusted site is ordinary web content running in your browser, with the same powers as
any web page you visit. Trust only publishers you know.

## Public sites and personal data

Publishing a site makes its files public. Web Hosting still shares one block store with
the other features of the same mistl instance, so keep these limits in mind:

| Asked in | Blocks a peer can fetch if it knows their CID |
| --- | --- |
| `mistl-web-v1` | Blocks of sites you published or installed |
| Any other room mistl joins (storage, bots, chat relay, AI and so on) | Any block in mistl's store, sites and `mistl store put` files alike |
| Any room, including `mistl-web-v1` | Blocks in mistlib's separate cache, which folder sharing and the chat relay use |

- A CID is an address, not a permission. Peers have to know it to ask for a block, and
  mistl does not list your CIDs to them, but anyone who learns one can use it.
- `mistl store put` stores the file unencrypted. `mistl store put-file` encrypts it with a
  passphrase first. Being able to fetch an encrypted block does not decrypt it.
- `mistl web rm` stops serving a site from your machine in `mistl-web-v1`. Copies that
  others installed stay with them.

If a machine handles personal data, separate the two uses:

1. Publish from another instance, which has its own identity, configuration and block
   store. Do not point `storage.blocks_dir` of both at the same folder.

   ```sh
   mistl --instance public-web daemon start
   mistl --instance public-web network on
   mistl --instance public-web config show    # check that [web] listen differs
   mistl --instance public-web upload ./dist
   ```

   The site id comes from the identity, so a site published from a new instance gets a new
   URL. Use a separate OS account or machine for stronger separation: instances of one
   account can read each other's files.
2. On the personal instance, run `mistl config set web.enabled false`. This also stops
   playing sites there.
3. Encrypt personal files before storing them (`mistl store put-file`), and join only the
   rooms you need.
4. Upload a folder that holds nothing but the build output. Run `mistl upload --dry-run`
   first to see the file list.

## Configuration

```toml
[web]
enabled = true                  # host sites: gateway + room mistl-web-v1
listen = "127.0.0.1:6490"       # loopback only; keep the port stable (it is part of each site's origin)
max_site_bytes = 2147483648     # largest site published or installed here
```

`enabled` and `listen` take effect after an automatic daemon restart. Dev builds pick a
free port on first run so they don't collide with an installed release.
