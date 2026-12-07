// Lantern Paths: rotate path tiles until light from the flame reaches every
// lantern. Self-contained: no network requests and no external assets.
// Progress stays in this site's localStorage, so a returning player picks up
// the level they left, with the tiles as they left them.
(() => {
  'use strict';

  const STORAGE_KEY = 'lantern-paths:v1';
  const LEVELS = 12;
  const SVG_NS = 'http://www.w3.org/2000/svg';
  // Connection bits, clockwise from north.
  const N = 1, E = 2, S = 4, W = 8;
  const DIRS = [
    { bit: N, dr: -1, dc: 0, opposite: S },
    { bit: E, dr: 0, dc: 1, opposite: W },
    { bit: S, dr: 1, dc: 0, opposite: N },
    { bit: W, dr: 0, dc: -1, opposite: E },
  ];

  const ja = /^ja\b/i.test(navigator.language || '');
  const TEXT = ja ? {
    title: '灯りの小径',
    tagline: 'タイルを回して、中央の火からすべての灯籠に光を届けましょう。',
    level: 'レベル {n} / {total}',
    moves: '手数 {n}',
    best: '最少 {n}',
    bestNone: '最少 -',
    welcomeNew: 'はじめまして。タイルをタップ (またはクリック) すると右に回ります。',
    welcomeBack: 'おかえりなさい。レベル {n} の続きからです (ここまで {moves} 手)。前回: {date}',
    welcomeBackDone: 'おかえりなさい。{cleared} / {total} レベルをクリア済みです。前回: {date}',
    cleared: '{n} 手ですべての灯籠がともりました！',
    allDone: 'すべての小径に灯りがともりました。好きなレベルをもう一度遊べます。',
    next: '次のレベルへ',
    reset: 'やり直す',
    levels: 'レベル選択',
    locked: '未開放',
    unplayed: '未クリア',
    savedNote: '記録はこのブラウザの中にだけ保存されます。',
    notSaved: 'このブラウザでは記録を保存できません。',
    erase: '記録を消す',
    eraseConfirm: 'このゲームの記録をすべて消しますか？',
    board: 'パズル盤面',
    tile: '{r} 行 {c} 列',
    tileLit: '{r} 行 {c} 列、点灯',
  } : {
    title: 'Lantern Paths',
    tagline: 'Rotate the tiles so light from the central flame reaches every lantern.',
    level: 'Level {n} / {total}',
    moves: 'Moves {n}',
    best: 'Best {n}',
    bestNone: 'Best -',
    welcomeNew: 'Welcome! Tap or click a tile to turn it clockwise.',
    welcomeBack: 'Welcome back. You are on level {n} ({moves} moves so far). Last visit: {date}',
    welcomeBackDone: 'Welcome back. {cleared} of {total} levels cleared. Last visit: {date}',
    cleared: 'Every lantern is lit, in {n} moves!',
    allDone: 'You lit every path. Replay any level below.',
    next: 'Next level',
    reset: 'Shuffle again',
    levels: 'Levels',
    locked: 'locked',
    unplayed: 'not cleared',
    savedNote: 'Progress is saved in this browser only.',
    notSaved: 'This browser does not let the game save progress.',
    erase: 'Erase progress',
    eraseConfirm: 'Erase all progress for this game?',
    board: 'Puzzle board',
    tile: 'row {r}, column {c}',
    tileLit: 'row {r}, column {c}, lit',
  };

  const fmt = (s, vars) => s.replace(/\{(\w+)\}/g, (_, k) => String(vars[k]));
  const $ = id => document.getElementById(id);

  // ---- Level generation (deterministic per level) ----

  // mulberry32: small seeded PRNG, so level N is the same board for everyone.
  function rng(seed) {
    let a = seed >>> 0;
    return () => {
      a = (a + 0x6d2b79f5) >>> 0;
      let t = a;
      t = Math.imul(t ^ (t >>> 15), t | 1);
      t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  }

  const sizeFor = level => Math.min(4 + Math.floor((level - 1) / 3), 7);

  function rotate(mask, k) {
    let m = mask;
    for (let i = 0; i < (k & 3); i++) m = ((m << 1) | (m >> 3)) & 15;
    return m;
  }

  // A random spanning tree grown from the centre (the flame): every tile is
  // reachable, and the leaves become lanterns.
  function generate(level) {
    const size = sizeFor(level);
    const rand = rng(0x5eed + level * 7919);
    const count = size * size;
    const solution = new Array(count).fill(0);
    const seen = new Array(count).fill(false);
    const source = Math.floor(size / 2) * size + Math.floor(size / 2);
    const open = [source];
    seen[source] = true;
    while (open.length) {
      const at = rand() < 0.5 ? open.length - 1 : Math.floor(rand() * open.length);
      const cur = open[at];
      const r = Math.floor(cur / size), c = cur % size;
      const options = DIRS.filter(d => {
        const nr = r + d.dr, nc = c + d.dc;
        return nr >= 0 && nr < size && nc >= 0 && nc < size && !seen[nr * size + nc];
      });
      if (!options.length) {
        open.splice(at, 1);
        continue;
      }
      const d = options[Math.floor(rand() * options.length)];
      const next = (r + d.dr) * size + (c + d.dc);
      solution[cur] |= d.bit;
      solution[next] |= d.opposite;
      seen[next] = true;
      open.push(next);
    }
    return { size, source, solution, scramble: scramble(size, source, solution, rand) };
  }

  function scramble(size, source, solution, rand) {
    const turns = solution.map(() => Math.floor(rand() * 4));
    for (let guard = 0; guard < 100 && allLit(litSet(size, source, solution, turns)); guard++) {
      const i = Math.floor(rand() * turns.length);
      turns[i] = (turns[i] + 1) % 4;
    }
    return turns;
  }

  function litSet(size, source, solution, turns) {
    const mask = i => rotate(solution[i], turns[i]);
    const lit = new Array(size * size).fill(false);
    const queue = [source];
    lit[source] = true;
    while (queue.length) {
      const cur = queue.shift();
      const r = Math.floor(cur / size), c = cur % size;
      const m = mask(cur);
      for (const d of DIRS) {
        if (!(m & d.bit)) continue;
        const nr = r + d.dr, nc = c + d.dc;
        if (nr < 0 || nr >= size || nc < 0 || nc >= size) continue;
        const next = nr * size + nc;
        if (lit[next] || !(mask(next) & d.opposite)) continue;
        lit[next] = true;
        queue.push(next);
      }
    }
    return lit;
  }

  const allLit = lit => lit.every(Boolean);

  // ---- Saved progress ----

  let storageOk = true;

  function emptySave() {
    return { v: 1, unlocked: 1, best: {}, current: null, visits: 0, lastVisit: null };
  }

  function loadSave() {
    let raw = null;
    try {
      raw = localStorage.getItem(STORAGE_KEY);
    } catch {
      storageOk = false;
    }
    if (!raw) return emptySave();
    try {
      const v = JSON.parse(raw);
      if (!v || v.v !== 1) return emptySave();
      const save = emptySave();
      if (Number.isInteger(v.unlocked)) save.unlocked = Math.min(Math.max(v.unlocked, 1), LEVELS);
      if (v.best && typeof v.best === 'object') {
        for (const [k, n] of Object.entries(v.best)) {
          const level = Number(k);
          if (Number.isInteger(level) && level >= 1 && level <= LEVELS && Number.isInteger(n) && n >= 0) {
            save.best[level] = n;
          }
        }
      }
      if (v.current && typeof v.current === 'object') save.current = v.current;
      if (Number.isInteger(v.visits) && v.visits >= 0) save.visits = v.visits;
      if (Number.isFinite(v.lastVisit)) save.lastVisit = v.lastVisit;
      return save;
    } catch {
      return emptySave();
    }
  }

  function persist() {
    save.current = { level: game.level, turns: game.turns.slice(), moves: game.moves };
    try {
      localStorage.setItem(STORAGE_KEY, JSON.stringify(save));
      storageOk = true;
    } catch {
      storageOk = false;
    }
    $('saved-note').textContent = storageOk ? TEXT.savedNote : TEXT.notSaved;
  }

  const validTurns = (turns, count) =>
    Array.isArray(turns) && turns.length === count && turns.every(t => Number.isInteger(t) && t >= 0 && t <= 3);

  // ---- Game ----

  const save = loadSave();
  const returning = save.visits > 0;
  const lastVisit = save.lastVisit;
  let game = null;
  let tiles = [];
  const board = $('board');

  function startLevel(level, { restore = null, reshuffle = false } = {}) {
    const puzzle = generate(level);
    let turns = puzzle.scramble.slice();
    let moves = 0;
    if (restore && restore.level === level && validTurns(restore.turns, puzzle.solution.length)) {
      turns = restore.turns.slice();
      moves = Number.isInteger(restore.moves) && restore.moves >= 0 ? restore.moves : 0;
    } else if (reshuffle) {
      turns = scramble(puzzle.size, puzzle.source, puzzle.solution, Math.random);
    }
    game = { level, puzzle, turns, spin: turns.slice(), moves, solved: false };
    game.solved = allLit(currentLit());
    buildBoard();
    render();
    persist();
  }

  function currentLit() {
    const { size, source, solution } = game.puzzle;
    return litSet(size, source, solution, game.turns);
  }

  function svgEl(name, attrs) {
    const el = document.createElementNS(SVG_NS, name);
    for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, String(v));
    return el;
  }

  function buildBoard() {
    const { size, source, solution } = game.puzzle;
    board.replaceChildren();
    board.classList.remove('won');
    board.style.setProperty('--n', String(size));
    board.setAttribute('aria-label', TEXT.board);
    tiles = solution.map((mask, i) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'tile';
      const svg = svgEl('svg', { viewBox: '0 0 100 100', 'aria-hidden': 'true' });
      for (const d of DIRS) {
        if (mask & d.bit) {
          svg.append(svgEl('line', { x1: 50, y1: 50, x2: 50 + d.dc * 50, y2: 50 + d.dr * 50, class: 'path' }));
        }
      }
      const degree = DIRS.filter(d => mask & d.bit).length;
      if (i === source) {
        button.classList.add('source');
        svg.append(svgEl('circle', { cx: 50, cy: 50, r: 20, class: 'flame' }));
      } else if (degree === 1) {
        svg.append(svgEl('circle', { cx: 50, cy: 50, r: 17, class: 'lamp' }));
      } else {
        svg.append(svgEl('circle', { cx: 50, cy: 50, r: 9, class: 'joint' }));
      }
      button.append(svg);
      button.addEventListener('click', () => turn(i));
      board.append(button);
      return { button, svg };
    });
  }

  function turn(i) {
    if (game.solved) return;
    game.turns[i] = (game.turns[i] + 1) % 4;
    game.spin[i] += 1; // always animate clockwise, never back through 0
    game.moves += 1;
    const lit = currentLit();
    if (allLit(lit)) {
      game.solved = true;
      const best = save.best[game.level];
      save.best[game.level] = best === undefined ? game.moves : Math.min(best, game.moves);
      save.unlocked = Math.max(save.unlocked, Math.min(game.level + 1, LEVELS));
      board.classList.add('won');
    }
    render(lit);
    persist();
  }

  function render(lit = currentLit()) {
    const size = game.puzzle.size;
    tiles.forEach(({ button, svg }, i) => {
      svg.style.transform = `rotate(${game.spin[i] * 90}deg)`;
      button.classList.toggle('lit', lit[i]);
      const vars = { r: Math.floor(i / size) + 1, c: (i % size) + 1 };
      button.setAttribute('aria-label', fmt(lit[i] ? TEXT.tileLit : TEXT.tile, vars));
    });
    $('level').textContent = fmt(TEXT.level, { n: game.level, total: LEVELS });
    $('moves').textContent = fmt(TEXT.moves, { n: game.moves });
    const best = save.best[game.level];
    $('best').textContent = best === undefined ? TEXT.bestNone : fmt(TEXT.best, { n: best });

    const result = $('result');
    const next = $('next');
    if (game.solved) {
      const everything = Object.keys(save.best).length === LEVELS;
      result.textContent = fmt(TEXT.cleared, { n: game.moves }) + (everything ? ` ${TEXT.allDone}` : '');
      result.hidden = false;
      next.hidden = game.level >= LEVELS;
    } else {
      result.hidden = true;
      next.hidden = true;
    }
    renderLevels();
  }

  function renderLevels() {
    const list = $('levels');
    list.replaceChildren();
    for (let level = 1; level <= LEVELS; level++) {
      const button = document.createElement('button');
      button.type = 'button';
      const best = save.best[level];
      const open = level <= save.unlocked || best !== undefined;
      button.disabled = !open;
      button.classList.toggle('current', level === game.level);
      button.classList.toggle('cleared', best !== undefined);
      const small = document.createElement('small');
      small.textContent = !open ? TEXT.locked : best === undefined ? TEXT.unplayed : fmt(TEXT.best, { n: best });
      button.append(String(level), small);
      button.addEventListener('click', () => startLevel(level));
      list.append(button);
    }
  }

  function welcome() {
    const el = $('welcome');
    if (!returning) {
      el.textContent = TEXT.welcomeNew;
      return;
    }
    const date = lastVisit
      ? new Date(lastVisit).toLocaleString(ja ? 'ja-JP' : undefined, { dateStyle: 'medium', timeStyle: 'short' })
      : '-';
    if (game.solved) {
      el.textContent = fmt(TEXT.welcomeBackDone, { cleared: Object.keys(save.best).length, total: LEVELS, date });
    } else {
      el.textContent = fmt(TEXT.welcomeBack, { n: game.level, moves: game.moves, date });
    }
  }

  // ---- Wiring ----

  document.documentElement.lang = ja ? 'ja' : 'en';
  document.title = TEXT.title;
  $('title').textContent = TEXT.title;
  $('tagline').textContent = TEXT.tagline;
  $('levels-title').textContent = TEXT.levels;
  $('reset').textContent = TEXT.reset;
  $('next').textContent = TEXT.next;
  $('erase').textContent = TEXT.erase;
  $('reset').addEventListener('click', () => startLevel(game.level, { reshuffle: true }));
  $('next').addEventListener('click', () => startLevel(Math.min(game.level + 1, LEVELS)));
  $('erase').addEventListener('click', () => {
    if (!window.confirm(TEXT.eraseConfirm)) return;
    try {
      localStorage.removeItem(STORAGE_KEY);
    } catch {
      // Nothing stored, or storage unavailable: start over either way.
    }
    Object.assign(save, emptySave(), { visits: 1, lastVisit: Date.now() });
    startLevel(1);
    $('welcome').textContent = TEXT.welcomeNew;
  });

  const saved = save.current;
  const startAt = saved && Number.isInteger(saved.level) && saved.level >= 1 && saved.level <= LEVELS
    ? saved.level
    : save.unlocked;
  save.visits += 1;
  save.lastVisit = Date.now();
  startLevel(startAt, { restore: saved });
  welcome();
})();
