// The page's pure parts: `node --test crates/widget/tests/*.test.js`.
const test = require('node:test');
const assert = require('node:assert');
const { WORDS, setLang, fmt, nameOf, iconFor, groups, moveOrder, lanesOf, summaryOf } = require('../ui/app.js');

const job = (id, label, seconds = 60, cmd = ['true']) => ({ id, label, cmd, estimate: { seconds } });

test('times read as minutes, then hours and minutes', () => {
  assert.strictEqual(fmt(null), '?');
  assert.strictEqual(fmt(20), '1m');
  assert.strictEqual(fmt(38 * 60), '38m');
  assert.strictEqual(fmt(110 * 60), '1h50m');
  assert.strictEqual(fmt(10 * 3600), '10h');
});

test('a job is named by its label, or else by its command', () => {
  assert.strictEqual(nameOf(job(1, 'LoRA 学習')), 'LoRA 学習');
  assert.strictEqual(nameOf(job(1, null, 1, ['/usr/bin/python3', 'train.py'])), 'python3 train.py');
});

test('the icon follows what the job is', () => {
  assert.strictEqual(iconFor(job(1, 'ComfyUI 立ち絵')), 'image');
  assert.strictEqual(iconFor(job(1, null, 1, ['blender', '-b', 'x.blend'])), 'box');
  assert.strictEqual(iconFor(job(1, 'gsplat 学習')), 'splat');
  assert.strictEqual(iconFor(job(1, 'LoRA 学習')), 'brain');
  assert.strictEqual(iconFor(job(1, '試し')), 'unknown');
});

test('neighbours with the same name are one row, and one unknown time makes the row unknown', () => {
  const g = groups([job(1, 'a'), job(2, 'a'), job(3, 'b', null), job(4, 'a'), job(5, 'b'), job(6, 'b', null)]);
  assert.deepStrictEqual(g.map(x => x.ids), [[1, 2], [3], [4], [5, 6]]);
  assert.deepStrictEqual(g.map(x => x.total), [120, null, 60, null]);
});

test('a dropped row moves in front of the row now after it', () => {
  const all = groups([job(1, 'a'), job(2, 'a'), job(3, 'b'), job(4, 'c')]);
  assert.deepStrictEqual(moveOrder(all, [3, 1, 4], 3, 9), { op: 'move', ids: [3], before: 1, version: 9 });
  assert.deepStrictEqual(moveOrder(all, [3, 4, 1], 1, 9), { op: 'move', ids: [1, 2], before: null, version: 9 });
  assert.strictEqual(moveOrder(all, [1, 3, 4], 3, 9), null); // dropped where it was
});

test('a row dropped last on screen goes in front of the rows hidden under +n', () => {
  const all = groups([job(1, 'a'), job(2, 'b'), job(3, 'c'), job(4, 'd'), job(5, 'e'), job(6, 'f')]);
  assert.deepStrictEqual(moveOrder(all, [2, 3, 4, 1], 1, 1), { op: 'move', ids: [1], before: 5, version: 1 });
});

test('times are rounded to minutes before hours are split off', () => {
  assert.strictEqual(fmt(3570), '1h');
  assert.strictEqual(fmt(7170), '2h');
  assert.strictEqual(fmt(3600 + 29 * 60 + 40), '1h30m');
});

const status = (over = {}) => ({
  gpu: { state: 'free', util: 0, mem_used: 0, mem_total: 1 }, hold: false, mode: 'auto', version: 1, ready: true,
  running: [], queue: [], recent: [], ...over,
});
const running = (id, label, elapsed, remaining, estimate) => ({ ...job(id, label, estimate), elapsed, remaining });

test('one quiet lane says why nothing runs, and unknown counts are not zero', () => {
  setLang('ja');
  assert.strictEqual(lanesOf(null, null)[0].name, '接続中…');
  assert.strictEqual(summaryOf(null, null).wait, null);
  assert.strictEqual(lanesOf(status(), '窓口に届かない')[0].name, '窓口に届かない');
  assert.strictEqual(summaryOf(status(), '窓口に届かない').run, null);
  assert.strictEqual(lanesOf(status({ hold: true, queue: [job(1, 'a')] }), null)[0].name, '一時停止中');
  assert.deepStrictEqual(summaryOf(status({ hold: true, queue: [job(1, 'a')] }), null).paused, true);
  assert.strictEqual(lanesOf(status({ ready: false }), null)[0].name, '記録を照合中…');
  assert.strictEqual(lanesOf(status({ gpu: { state: 'outside' } }), null)[0].icon, 'warn');
});

test('folded, the header still says why nothing may run, but not that all is quiet', () => {
  setLang('ja');
  assert.strictEqual(summaryOf(status({ gpu: { state: 'outside' } }), null).why, '窓口の外で使用中');
  assert.strictEqual(summaryOf(status({ gpu: { state: 'unmeasurable' } }), null).why, 'GPUが測れない');
  assert.strictEqual(summaryOf(status(), null).why, null);
  assert.strictEqual(summaryOf(status({ hold: true, gpu: { state: 'outside' } }), null).why, null); // paused says it
  assert.strictEqual(summaryOf(status({ running: [running(1, 'a', 30, 90, 120)], gpu: { state: 'outside' } }), null).why, null);
});

test('every running job has its own lane, and one past its estimate keeps a full bar', () => {
  const s = status({ running: [running(1, 'a', 600, null, 300), running(2, 'b', 30, 90, 120)] });
  const l = lanesOf(s, null);
  assert.deepStrictEqual(l.map(x => x.name), ['a', 'b']);
  assert.deepStrictEqual(l.map(x => x.fill), [100, 25]);
  assert.strictEqual(lanesOf(status({ running: [running(1, 'a', 10, null, null)] }), null)[0].fill, 0);
  // the one that ends first, with its lane's fill: the folded header is painted with it
  const first = summaryOf(s, null).soonest;
  assert.deepStrictEqual([first.icon, first.seconds, first.fill, first.pc], ['unknown', 90, 25, null]);
  assert.strictEqual(summaryOf(s, null).run, 2);
});

test('English has every word Japanese has, and the lanes speak it', () => {
  assert.deepStrictEqual(Object.keys(WORDS.en).sort(), Object.keys(WORDS.ja).sort());
  for (const w of Object.values(WORDS.en)) assert.ok(w && !/[\u3040-\u30ff\u4e00-\u9fff]/.test(w), w);
  setLang('en');
  assert.strictEqual(lanesOf(null, null)[0].name, 'Connecting…');
  assert.strictEqual(lanesOf(status({ hold: true }), null)[0].name, 'Paused');
  assert.strictEqual(summaryOf(status({ gpu: { state: 'outside' } }), null).why, 'In use outside the queue');
  setLang('ja');
});

test('the page holds no Japanese of its own, only keys that both languages have', () => {
  const html = require('node:fs').readFileSync(require('node:path').join(__dirname, '../ui/index.html'), 'utf8');
  assert.ok(!/[぀-ヿ一-鿿]/.test(html));
  for (const [, key] of html.matchAll(/data-t(?:-label)?="([^"]+)"/g)) assert.ok(WORDS.ja[key] && WORDS.en[key], key);
});
