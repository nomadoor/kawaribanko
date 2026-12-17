// The widget's page. Data comes as `feed` events (one JSON line of `kwb feed` each) and `pc`
// events (this PC's CPU and RAM); orders go back through the `send` command.
'use strict';

// ---- pure parts (also loaded by the tests under node) ----

const H = 3600, M = 60;
// Rounded to minutes first, so 59m30s reads 1h, not 60m.
function fmt(s) {
  if (s == null) return '?';
  const m = Math.max(1, Math.round(s / M));
  return m < 60 ? m + 'm' : Math.floor(m / 60) + 'h' + (m % 60 ? m % 60 + 'm' : '');
}

function nameOf(job) {
  if (job.label) return job.label;
  const words = job.cmd || [];
  const first = (words[0] || '').split('/').pop();
  return words.length > 1 ? first + ' ' + words.slice(1).join(' ') : first;
}

const KINDS = [['splat', /splat|3dgs|gaussian/i], ['image', /comfy|画像|立ち絵|生成|image|sdxl|flux/i],
  ['box', /blender|render|レンダ/i], ['brain', /train|lora|学習|finetune|fine-tune/i],
  ['film', /ffmpeg|video|動画|書き出し|encode/i]];
function iconFor(job) {
  const text = [job.label || '', ...(job.cmd || [])].join(' ');
  for (const [icon, re] of KINDS) if (re.test(text)) return icon;
  return 'unknown';
}

// Neighbours in the queue with the same name are one row (×n), moved together.
function groups(queue) {
  const out = [];
  for (const job of queue) {
    const name = nameOf(job), last = out[out.length - 1];
    if (last && last.name === name) last.jobs.push(job);
    else out.push({ name, icon: iconFor(job), jobs: [job] });
  }
  for (const g of out) {
    g.ids = g.jobs.map(j => j.id);
    g.key = g.ids[0];
    g.total = g.jobs.some(j => j.estimate.seconds == null) ? null : g.jobs.reduce((t, j) => t + j.estimate.seconds, 0);
  }
  return out;
}

// After a drag: the order that puts group `key` where it now stands among `keysAfter`.
function moveOrder(all, keysAfter, key, version) {
  const ids = all.find(g => g.key === key).ids;
  const at = keysAfter.indexOf(key);
  // The next group on screen, or else the first group hidden under "+n" that is not this one.
  let before = null;
  if (at + 1 < keysAfter.length) before = keysAfter[at + 1];
  else {
    const hidden = all.filter(g => !keysAfter.includes(g.key));
    if (hidden.length) before = hidden[0].key;
  }
  const was = all.map(g => g.key).filter(k => keysAfter.includes(k));
  if (was.join() === keysAfter.join()) return null; // dropped where it was
  return { op: 'move', ids, before, version };
}

// The page's words in Japanese and English; Rust says which (the `language` command).
const WORDS = {
  ja: {
    outside: '窓口の外で使用中', unmeasurable: 'GPUが測れない', connecting: '接続中…', checking: '記録を照合中…',
    paused: '一時停止中', resume: '再開', pause: '一時停止', reorder: '順番を動かす', backToAuto: '自動に戻す', auto: '自動',
    expand: '広げる', collapse: '畳む', on: 'オン', off: 'オフ', fromTray: 'トレイから出す', onDesktop: 'デスクトップに置く',
    settings: '設定', putAway: 'しまう', back: '戻る', opacity: '背景の透明度', placement: '置き方', onTop: 'いつも手前',
    atLogin: 'ログインで起こす', order: '並べ方'
  },
  en: {
    outside: 'In use outside the queue', unmeasurable: "Can't read the GPU", connecting: 'Connecting…', checking: 'Checking records…',
    paused: 'Paused', resume: 'Resume', pause: 'Pause', reorder: 'Move in the queue', backToAuto: 'Back to auto', auto: 'Auto',
    expand: 'Expand', collapse: 'Collapse', on: 'On', off: 'Off', fromTray: 'From the tray', onDesktop: 'On the desktop',
    settings: 'Settings', putAway: 'Back to the tray', back: 'Back', opacity: 'Background opacity', placement: 'Placement',
    onTop: 'Always on top', atLogin: 'Start at login', order: 'Order'
  }
};
let lang = 'en';
function setLang(code) { lang = code === 'ja' ? 'ja' : 'en' }
function t(key) { return WORDS[lang][key] }

const GPU_WORDS = { free: () => 'idle', outside: () => t('outside'), unmeasurable: () => t('unmeasurable') };

// One lane per running job, each with its own progress; when nothing runs, one quiet lane says
// why. Jobs on another PC (a `pc` field, for later) are told apart by colour.
function lanesOf(status, error) {
  if (error) return [{ icon: 'warn', name: error, seconds: null, fill: 0, idle: true }];
  if (!status) return [{ icon: 'idle', name: t('connecting'), seconds: null, fill: 0, idle: true }];
  if (!status.running.length) {
    let name = GPU_WORDS[status.gpu.state] ? GPU_WORDS[status.gpu.state]() : status.gpu.state, icon = 'idle';
    if (!status.ready) name = t('checking');
    else if (status.hold) name = t('paused');
    else if (status.gpu.state === 'outside' || status.gpu.state === 'unmeasurable') icon = 'warn';
    return [{ icon, name, seconds: null, fill: 0, idle: true }];
  }
  return status.running.map(run => {
    const left = run.remaining;
    // Past every estimate the daemon gives no remaining time: the bar stays full, not empty.
    const fill = left != null ? run.elapsed / (run.elapsed + left) : run.estimate.seconds != null ? 1 : 0;
    return { icon: iconFor(run), name: nameOf(run), seconds: left, fill: 100 * Math.min(1, fill), idle: false, pc: run.pc || null };
  });
}

// The header's words: how many run and wait, or that the owner paused. Folded, the header also
// carries the lane of the soonest end (its fill paints the header) or, when nothing runs, why
// nothing may run. Unknown counts are null, not 0.
function summaryOf(status, error) {
  if (error || !status) return { run: null, wait: null, paused: false, soonest: null, why: null };
  const lanes = lanesOf(status, null);
  let soonest = null, why = null;
  if (!lanes[0].idle) {
    const ends = lanes.filter(l => l.seconds != null);
    soonest = ends.length ? ends.reduce((a, b) => (b.seconds < a.seconds ? b : a)) : lanes[0];
  } else if (lanes[0].icon === 'warn') why = lanes[0].name;
  return { run: status.running.length, wait: status.queue.length, paused: status.hold, soonest, why };
}

if (typeof module !== 'undefined') module.exports = { WORDS, setLang, t, fmt, nameOf, iconFor, groups, moveOrder, lanesOf, summaryOf };

// ---- the page ----

if (typeof document !== 'undefined') {
  const T = window.__TAURI__;
  const invoke = (cmd, args) => T.core.invoke(cmd, args).catch(e => console.warn(cmd, e));
  const $ = id => document.getElementById(id);
  const NS = 'http://www.w3.org/2000/svg';
  const W = '#f2f2f2', G = '#5f5e66', ACC = '#ff5a2e';
  const el = (tag, cls, text) => { const e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e };
  const svg = (w, h) => { const s = document.createElementNS(NS, 'svg'); s.setAttribute('width', w); s.setAttribute('height', h); s.setAttribute('viewBox', `0 0 ${w} ${h}`); return s };
  const put = (id, node) => { $(id).replaceChildren(node) };

  // 5x7 dot digits
  const FONT = {
    '0': ['01110', '10001', '10011', '10101', '11001', '10001', '01110'], '1': ['00100', '01100', '00100', '00100', '00100', '00100', '01110'],
    '2': ['01110', '10001', '00001', '00010', '00100', '01000', '11111'], '3': ['11110', '00001', '00001', '01110', '00001', '00001', '11110'],
    '4': ['00010', '00110', '01010', '10010', '11111', '00010', '00010'], '5': ['11111', '10000', '11110', '00001', '00001', '10001', '01110'],
    '6': ['00110', '01000', '10000', '11110', '10001', '10001', '01110'], '7': ['11111', '00001', '00010', '00100', '01000', '01000', '01000'],
    '8': ['01110', '10001', '10001', '01110', '10001', '10001', '01110'], '9': ['01110', '10001', '10001', '01111', '00001', '00010', '01100'],
    '?': ['01110', '10001', '00001', '00110', '00100', '00000', '00100']
  };
  function dots(text, pitch, r) {
    const s = svg(([...text].length * 6 - 1) * pitch, 7 * pitch); let x = 0;
    for (const ch of text) {
      (FONT[ch] || FONT['?']).forEach((row, y) => [...row].forEach((b, i) => {
        if (b === '1') { const c = document.createElementNS(NS, 'circle'); c.setAttribute('cx', (x + i) * pitch + pitch / 2); c.setAttribute('cy', y * pitch + pitch / 2); c.setAttribute('r', r); c.setAttribute('fill', W); s.appendChild(c) }
      })); x += 6
    }
    return s
  }

  // 5x5 two-tone pixel icons (2 white, 1 gray). `dx` is an optical nudge in cells.
  const ICON = {
    splat: ['20102', '01010', '10201', '01010', '20102'], image: ['22222', '21112', '21212', '22112', '22222'], box: ['01110', '12221', '12221', '12221', '01110'],
    brain: ['02020', '21212', '02120', '21212', '02020'], unknown: ['02220', '20002', '00220', '00000', '00200'], film: ['21212', '22222', '20002', '22222', '21212'],
    pause: ['22022', '22022', '22022', '22022', '22022', '22022', '22022'], play: ['2000', '2200', '2220', '2222', '2220', '2200', '2000'], gear: ['10201', '02220', '22022', '02220', '10201'],
    minus: ['00000', '00000', '22222', '00000', '00000'], plus: ['00200', '00200', '22222', '00200', '00200'], back: ['00200', '02000', '22222', '02000', '00200'],
    idle: ['00000', '00000', '20202', '00000', '00000'], warn: ['00200', '00200', '00200', '00000', '00200']
  };
  const NUDGE = { play: .3 };
  function pix(name, cell, tone2 = W, tone1 = G) {
    const g = ICON[name], s = svg(g[0].length * cell, g.length * cell); const dx = (NUDGE[name] || 0) * cell;
    g.forEach((row, y) => [...row].forEach((b, x) => {
      if (b !== '0') { const r = document.createElementNS(NS, 'rect'); r.setAttribute('x', x * cell + dx); r.setAttribute('y', y * cell); r.setAttribute('width', cell); r.setAttribute('height', cell); r.setAttribute('fill', b === '2' ? tone2 : tone1); s.appendChild(r) }
    })); s.style.overflow = 'visible'; return s
  }
  // The header's buttons in round dots, like the digits: a fold chevron that turns over, pause,
  // play and the gear. Rows of '1' are dots.
  const DOTICON = {
    up: ['0001000', '0010100', '0100010', '1000001'], down: ['1000001', '0100010', '0010100', '0001000'],
    pause: ['101', '101', '101', '101', '101'], play: ['100', '110', '111', '110', '100'],
    gear: ['10101', '01110', '11011', '01110', '10101'],
    left: ['0001', '0010', '0100', '1000', '0100', '0010', '0001'],
    close: ['10001', '01010', '00100', '01010', '10001'],
  };
  function dotIcon(name, pitch, color) {
    const g = DOTICON[name], s = svg(g[0].length * pitch, g.length * pitch);
    g.forEach((row, y) => [...row].forEach((b, x) => {
      if (b === '1') { const c = document.createElementNS(NS, 'circle'); c.setAttribute('cx', x * pitch + pitch / 2); c.setAttribute('cy', y * pitch + pitch / 2); c.setAttribute('r', pitch * .36); c.setAttribute('fill', color); s.appendChild(c) }
    }));
    return s
  }

  function grip() {
    const s = svg(8, 12); for (let y = 0; y < 3; y++)for (let x = 0; x < 2; x++) {
      const c = document.createElementNS(NS, 'circle');
      c.setAttribute('cx', 1.25 + x * 5.5); c.setAttribute('cy', 1.25 + y * 4.75); c.setAttribute('r', 1.25); c.setAttribute('fill', W); s.appendChild(c)
    } return s
  }

  const SHOW = 4;
  let status = null, error = null, pc = { cpu: null, ram: null }, all = [], view = 'full', dragging = false, waitingRedraw = false;

  // Time left in dots: seconds under a minute, then minutes, or hours and smaller minutes past an hour.
  function timeDots(seconds, pitch, r) {
    const n = el('div', 'num'), unit = t => el('span', 'unit', t);
    if (seconds == null) { n.append(dots('?', pitch, r)); return n }
    // Whole seconds counted down (59.7 is 59 s, never 60 s); a minute and more is minutes.
    if (seconds < M) { n.append(dots(String(Math.max(1, Math.floor(seconds))), pitch, r), unit('s')); return n }
    const m = Math.max(1, Math.round(seconds / M));
    if (m < 60) n.append(dots(String(m), pitch, r), unit('m'));
    else {
      n.append(dots(String(Math.floor(m / 60)), pitch, r), unit('h'));
      if (m % 60) n.append(dots(String(m % 60).padStart(2, '0'), pitch * .75, r * .75), unit('m'));
    }
    return n
  }

  const TEAL = ['#3fc6b4', '#1f6259'];
  let shownHeld = null, shownMode = null;
  function setPlay(held) {
    if (held === shownHeld) return; // the button is not rebuilt under a pressing finger
    shownHeld = held;
    // Same weight as the other header buttons; only while paused it turns to the accent.
    put('play', dotIcon(held ? 'play' : 'pause', 2.6, held ? ACC : '#c9c8ce'));
    $('play').setAttribute('aria-label', t(held ? 'resume' : 'pause'))
  }

  function rowFor(g) {
    const r = el('div', 'row'); r.title = g.jobs.map(j => '#' + j.id + ' ' + nameOf(j)).join('\n'); r.key = g.key;
    const ic = el('span', 'ic'); ic.append(pix(g.icon, 2.4));
    const nm = el('span', 'nm', g.name); if (g.jobs.length > 1) nm.append(el('span', 'n', '×' + g.jobs.length));
    const gp = el('span', 'grip'); gp.setAttribute('role', 'button'); gp.setAttribute('aria-label', t('reorder')); gp.append(grip());
    gp.onpointerdown = e => drag(e, r, gp);
    r.append(ic, nm, el('span', 't', fmt(g.total)), gp); return r
  }

  function laneFor(l) {
    const row = el('div', 'lane' + (l.idle ? ' idle' : '') + (l.pc ? ' sub' : ''));
    const f = el('div', 'fill'); f.style.width = l.fill + '%';
    const tint = l.idle ? [W, G] : l.pc ? TEAL : [ACC, '#8a3a26'];
    const name = el('span', 'nmw'); const cap = el('span', 'cap', l.name); cap.title = l.name; name.append(cap);
    if (l.pc) name.append(el('span', 'tag', l.pc));
    row.append(f, pix(l.icon, 2, ...tint), name);
    if (!l.idle) row.append(timeDots(l.seconds, 3.4, 1.35));
    return row
  }

  const kv = (k, v) => { const c = el('span', 'cap'); c.append(k); const b = el('b'); b.textContent = v == null ? '–' : v; c.append(b); return c };

  // A move sent and not yet seen in a status: the list stays as dropped meanwhile.
  let pending = null;
  const listFrozen = () => pending && !error && status && status.version === pending.version && Date.now() < pending.until;

  function draw() {
    if (dragging) { waitingRedraw = true; return }
    const sum = summaryOf(status, error), held = sum.paused;
    $('kw').classList.toggle('paused', held);
    setPlay(held);

    // header: the soonest end when folded, then the counts or that it is paused
    const head = $('sum'); head.replaceChildren();
    const mini = view === 'mini', soon = mini ? sum.soonest : null;
    const hf = $('hfill'); hf.hidden = !soon;
    if (soon) {
      hf.style.width = soon.fill + '%'; hf.classList.toggle('sub', !!soon.pc);
      const ft = el('span', 'ft'); ft.append(pix(soon.icon, 2, ...(soon.pc ? TEAL : [ACC, '#8a3a26'])), timeDots(soon.seconds, 2.4, .95)); head.append(ft);
    }
    if (mini && sum.why) { const w = el('span', 'why'); w.append(pix('warn', 2, W, G), el('span', 'cap', sum.why)); head.append(w) }
    if (error) head.append(el('span', 'cap st', 'offline'));
    else if (held) head.append(el('span', 'cap st', 'paused'));
    else head.append(kv('run', sum.run));
    head.append(kv('wait', sum.wait));

    $('lanes').replaceChildren(...lanesOf(status, error).map(laneFor));

    if (!listFrozen()) {
      pending = null;
      all = status && !error ? groups(status.queue) : [];
      const list = $('list'); list.replaceChildren();
      for (const g of all.slice(0, SHOW)) list.append(rowFor(g));
      if (all.length > SHOW) { const m = el('div', 'more'); m.append(el('span', 'cap', '+' + (all.length - SHOW))); list.append(m) }
    }

    const mode = status && !error ? status.mode : null;
    if (mode !== shownMode) {
      shownMode = mode;
      const order = $('order'); order.replaceChildren();
      if (mode === 'manual') { const a = el('span', 'act', t('backToAuto')); a.setAttribute('role', 'button'); a.onclick = () => order_('auto').catch(() => {}); order.append(a) }
      else order.append(el('span', null, mode ? t('auto') : '–'));
    }
    drawPerf();
  }

  function drawPerf() {
    const gpu = status && !error ? status.gpu : null;
    const vram = gpu && gpu.mem_total && gpu.mem_used != null ? 100 * gpu.mem_used / gpu.mem_total : null;
    const perf = [['gpu', gpu && gpu.util], ['vram', vram], ['cpu', pc.cpu], ['ram', pc.ram]];
    const p = $('perf'); p.replaceChildren();
    for (const [k, v] of perf) {
      const c = el('div'); const top = el('div', 'top'); top.append(el('span', 'cap', k), el('span', 'v', v == null ? '–' : Math.round(v)));
      const bar = el('div', 'bar'), i = el('i'); i.style.width = (v == null ? 0 : Math.min(100, v)) + '%';
      if (k === 'gpu' && gpu && gpu.state === 'outside') i.className = 'hot';
      bar.append(i); c.append(top, bar); p.append(c)
    }
    fit();
  }

  let nextId = 1;
  function order_(op, extra = {}) {
    const id = nextId++;
    return T.core.invoke('send', { id, op, ...extra }).then(() => id, e => { console.warn('send', e); throw e });
  }

  // FLIP: move rows in the DOM, then slide each from where it was
  const rows = () => [...$('list').querySelectorAll('.row')];
  function flip(mutate, skip) {
    const before = new Map(rows().map(r => [r, r.getBoundingClientRect().top])); mutate();
    for (const r of rows()) {
      if (r === skip) continue; const dy = before.get(r) - r.getBoundingClientRect().top; if (!dy) continue;
      r.style.transition = 'none'; r.style.transform = `translateY(${dy}px)`; r.getBoundingClientRect();
      r.style.transition = 'transform .18s cubic-bezier(.2,.7,.3,1),opacity .2s,background .15s'; r.style.transform = ''
    }
  }
  function drag(e, row, handle) {
    if (dragging || pending || e.button !== 0 || !status) return;
    e.preventDefault(); dragging = true; const kw = $('kw'), list = $('list'); kw.classList.add('dragging'); row.classList.add('lift');
    handle.setPointerCapture(e.pointerId); // the release is ours even outside the window
    const startY = e.clientY, base = row.getBoundingClientRect().top; row.style.transition = 'none';
    const lookedAt = status.version, seen = status.queue.map(j => j.id);
    const move = ev => {
      const y = ev.clientY; row.style.transform = `translateY(${base + (y - startY) - row.getBoundingClientRect().top + parseFloat(row.style.transform.slice(11) || 0)}px)`;
      const others = rows().filter(r => r !== row); const mid = row.getBoundingClientRect().top + 16;
      const target = others.find(r => { const b = r.getBoundingClientRect(); return mid < b.top + 16 });
      const want = target || null; const now = row.nextElementSibling && row.nextElementSibling.classList.contains('row') ? row.nextElementSibling : null;
      if (want !== now) {
        const keep = row.getBoundingClientRect().top;
        flip(() => list.insertBefore(row, want || list.querySelector('.more')), row);
        const t = parseFloat(row.style.transform.slice(11) || 0); row.style.transform = `translateY(${t + keep - row.getBoundingClientRect().top}px)`
      }
    };
    let over = false;
    const finish = (drop) => {
      if (over) return; over = true;
      handle.removeEventListener('pointermove', move); handle.removeEventListener('pointerup', up);
      handle.removeEventListener('pointercancel', cancel); handle.removeEventListener('lostpointercapture', cancel);
      window.removeEventListener('blur', cancel);
      kw.classList.remove('dragging'); row.style.transition = 'transform .18s cubic-bezier(.2,.7,.3,1),background .15s'; row.style.transform = '';
      setTimeout(() => {
        row.classList.remove('lift'); dragging = false; waitingRedraw = false;
        const o = drop && status.version === lookedAt ? moveOrder(all, rows().map(r => r.key), row.key, lookedAt) : null;
        if (!o) { draw(); return } // nothing moved, or the queue changed meanwhile: show it as it is
        // The queue as it was seen goes along: a different one now refuses the move.
        const id = nextId;
        pending = { version: lookedAt, until: Date.now() + 3000, id };
        setTimeout(() => { if (pending && pending.id === id) { pending = null; draw() } }, 3100);
        order_(o.op, { ids: o.ids, before: o.before, version: o.version, order: seen })
          .catch(() => { if (pending && pending.id === id) { pending = null; draw() } });
      }, 180)
    };
    const up = () => finish(true), cancel = () => finish(false);
    handle.addEventListener('pointermove', move); handle.addEventListener('pointerup', up);
    handle.addEventListener('pointercancel', cancel); handle.addEventListener('lostpointercapture', cancel);
    window.addEventListener('blur', cancel)
  }

  // The window takes the card's size.
  let lastSize = '';
  function fit() {
    const r = $('kw').getBoundingClientRect(), size = Math.ceil(r.width) + 'x' + Math.ceil(r.height);
    if (size === lastSize) return;
    lastSize = size;
    T.core.invoke('fit', { width: r.width, height: r.height }).catch(() => { lastSize = '' });
  }

  // Folding leaves the header alone, at the same width and place, so the same button folds and
  // unfolds however fast it is clicked. It switches at once: folded, the lane's fill is drawn in
  // the header, the same width and colour, so no movement is needed to see where it went.
  let back = 'full';
  function show(v) {
    if (v === 'settings') back = view === 'mini' ? 'mini' : 'full';
    view = v;
    $('full').hidden = v !== 'full'; $('settings').hidden = v !== 'settings';
    $('kw').classList.toggle('folded', v === 'mini');
    put('fold', dotIcon(v === 'mini' ? 'down' : 'up', 2.2, '#c9c8ce')); $('fold').setAttribute('aria-label', t(v === 'mini' ? 'expand' : 'collapse'));
    if (v !== 'settings') localStorage.setItem('view', v);
    draw()
  }

  put('gear', dotIcon('gear', 2.6, '#c9c8ce'));
  // The gear opens settings and closes them again; the fold button also leaves them.
  $('gear').onclick = () => show(view === 'settings' ? back : 'settings');
  $('fold').onclick = () => show(view === 'settings' ? back : view === 'mini' ? 'full' : 'mini');
  put('backicon', dotIcon('left', 2.2, '#f2f2f2'));
  $('setback').onclick = () => show(back);
  // Shown only while floating (dragged off the taskbar): back into the tray.
  put('shut', dotIcon('close', 2.2, '#c9c8ce'));
  $('shut').onclick = () => T.core.invoke('close').catch(() => {});
  $('play').onclick = () => { if (status && !error) order_(status.hold ? 'release' : 'hold').catch(() => {}) };

  // Only the card's background thins; words, icons and bars stay solid.
  const clear = Number(localStorage.getItem('clear') || 0);
  const setClear = v => { $('kw').style.setProperty('--bg', String(1 - v / 100)); localStorage.setItem('clear', v) };
  $('op').value = clear; setClear(clear);
  $('op').oninput = e => setClear(Number(e.target.value));
  const setTop = on => {
    $('top').textContent = t(on ? 'on' : 'off'); $('top').classList.toggle('on', on); localStorage.setItem('top', on ? '1' : '0');
    T.core.invoke('set_on_top', { on }).catch(() => {})
  };
  $('top').onclick = () => setTop(!$('top').classList.contains('on'));
  setTop(localStorage.getItem('top') !== '0');
  // Out of the tray (beside the icon, away on a click elsewhere) or kept on the desktop. Out of
  // the tray it is always in front while out, so "いつも手前" is for the desktop only.
  const showPlace = tray => {
    $('place').textContent = t(tray ? 'fromTray' : 'onDesktop'); $('place').classList.toggle('on', tray);
    $('toprow').hidden = tray
  };
  $('place').onclick = () => {
    const tray = !$('place').classList.contains('on');
    T.core.invoke('set_placement', { tray }).then(() => { showPlace(tray); if (!tray) setTop($('top').classList.contains('on')) }).catch(() => {})
  };
  invoke('placement').then(tray => { if (tray != null) showPlace(tray) });
  // Starting with the login lives in Windows (the Run key), not in the page's storage.
  const showAuto = on => { $('auto').textContent = t(on ? 'on' : 'off'); $('auto').classList.toggle('on', on) };
  $('auto').onclick = () => invoke('autostart', { on: !$('auto').classList.contains('on') }).then(on => { if (on != null) showAuto(on) });
  invoke('autostart', {}).then(on => { if (on != null) showAuto(on) });

  function hear(line) {
    let msg; try { msg = JSON.parse(line) } catch { return }
    if (msg.status) { status = msg.status; error = null; draw() }
    else if (msg.error) { error = msg.error; draw() }
    else if (msg.reply && pending && msg.reply.id === pending.id) {
      if (!msg.reply.ok) { pending = null; draw() } // refused: show the queue as it is
    }
  }
  T.event.listen('feed', ev => hear(ev.payload));
  const stick = e => { if (e) for (const side of ['left', 'top', 'right', 'bottom']) $('kw').classList.toggle('st-' + side, !!e[side]) };
  T.event.listen('stuck', ev => stick(ev.payload));
  // Out of the tray it slides out from the taskbar's side and back in, as Windows' own flyouts
  // do (see pop.rs): out of sight first, then the window shows and the card slides out.
  const away = { left: 'translateX(-100%)', right: 'translateX(100%)', top: 'translateY(-100%)', bottom: 'translateY(100%)' };
  const slide = (to, how) => { document.body.style.transition = how; document.body.style.transform = to };
  // No side: where it was left floating, it fades in.
  T.event.listen('pop', ev => {
    const b = document.body.style;
    if (!ev.payload) { slide('', 'none'); b.transition = 'none'; b.opacity = '0' }
    else { b.opacity = ''; slide(away[ev.payload], 'none') }
    document.body.getBoundingClientRect();
    const out = ev.payload ? () => slide('', 'transform 267ms cubic-bezier(.1,.9,.2,1)') : () => { b.transition = 'opacity 150ms'; b.opacity = '' };
    T.core.invoke('ready')
      .then(() => requestAnimationFrame(() => requestAnimationFrame(out)))
      .catch(() => { b.transition = 'none'; b.opacity = ''; slide('', 'none') })
  });
  // The window reaches over the gap to the taskbar; the gap stays clear on that side.
  const pad = side => {
    const b = document.body.style; b.padding = '';
    if (side) b['padding' + side[0].toUpperCase() + side.slice(1)] = '12px'
  };
  T.event.listen('pad', ev => pad(ev.payload));
  T.event.listen('unpop', ev => {
    if (ev.payload) slide(away[ev.payload], 'transform 167ms cubic-bezier(.7,0,1,.5)');
    else { document.body.style.transition = 'opacity 150ms'; document.body.style.opacity = '0' } // floating: it fades
  });
  T.event.listen('float', ev => { $('shut').hidden = !ev.payload });
  T.core.invoke('stuck').then(stick).catch(() => {});
  // Loaded again after its renderer died (see revive.rs): the gap and the close button as they are.
  T.core.invoke('shape').then(s => { pad(s.pad); $('shut').hidden = !s.float }).catch(() => {});
  T.event.listen('pc', ev => { pc = ev.payload; if (!dragging) drawPerf() });
  T.core.invoke('last').then(line => { if (line && !status && !error) hear(line) }).catch(() => {});

  // The words follow the language Rust chose (index.html holds only their keys).
  const words = () => {
    document.documentElement.lang = lang;
    for (const e of document.querySelectorAll('[data-t]')) e.textContent = t(e.dataset.t);
    for (const e of document.querySelectorAll('[data-t-label]')) e.setAttribute('aria-label', t(e.dataset.tLabel));
    for (const id of ['top', 'auto']) $(id).textContent = t($(id).classList.contains('on') ? 'on' : 'off');
    $('place').textContent = t($('place').classList.contains('on') ? 'fromTray' : 'onDesktop');
    shownHeld = null; shownMode = null; // drawn again in the language
  };
  const start = code => { setLang(code); words(); show(localStorage.getItem('view') === 'mini' ? 'mini' : 'full') };
  T.core.invoke('language').then(start, () => start('en'));
}
