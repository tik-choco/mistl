# Lantern Paths (example Web Game)

A small original puzzle for MISTL Web Hosting. Rotate the path tiles until light
from the central flame reaches every lantern. There are 12 levels, from 4×4 to
7×7.

- The `site/` folder is what gets published. It holds `index.html`, `style.css`,
  `game.js` and `icon.svg` (about 20 KB in total).
- It has no dependencies: no CDN, web fonts, analytics or API calls, and no
  third-party art. It works offline once installed.
- Progress (current level, the tiles as you left them, best move counts, last
  visit) is saved in the site's `localStorage`. When you come back, the game
  says where you left off. Each site has its own origin, so this data stays
  with this site on this machine. Republishing under the same name keeps it.

Publish it from the repository root:

```sh
mistl upload examples/lantern-paths/site
```

The site name is `lantern-paths`: for a folder named `site`, the name comes from
its parent folder. The printed Play URL is the one to use as the work's URL in
GDM World.

To try the whole flow (publish, first play, the publisher going offline, a
second player, and an offline return visit), see
[the Web Hosting playtest guide](../../docs/web-playtest.md).
