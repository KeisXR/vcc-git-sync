// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const { test } = require('node:test');

// Small DOM/IPC fixture: run the actual app script and its event handlers.
class Element {
  constructor(tag = 'div') {
    this.tagName = tag;
    this.children = [];
    this.dataset = {};
    this.listeners = {};
    this.attributes = {};
    this.textContent = '';
    this.value = '';
    this.checked = false;
    this.disabled = false;
    this.hidden = false;
  }
  append(...nodes) { this.children.push(...nodes); }
  replaceChildren(...nodes) { this.children = nodes; }
  addEventListener(name, handler) { this.listeners[name] = handler; }
  setAttribute(name, value) { this.attributes[name] = value; }
  querySelectorAll(selector) {
    const nodes = this.children.flatMap(child => [child, ...child.querySelectorAll('*')]);
    if (selector === '*') return nodes;
    return nodes.filter(node => selector.split(', ').includes(node.tagName));
  }
}

async function app(handlers = {}) {
  const ids = new Map();
  const calls = [];
  const registry = { tray: { label: '停止中', detail: '' }, projects: [] };
  const snapshot = { label: '停止中', detail: '', projects: [], notices: [] };
  const document = {
    querySelector(id) {
      if (!ids.has(id)) ids.set(id, new Element());
      return ids.get(id);
    },
    querySelectorAll(selector) {
      return this.querySelector('#conflict-body').querySelectorAll('input')
        .filter(node => !selector.endsWith(':checked') || node.checked);
    },
    createElement: tag => new Element(tag),
    createTextNode: text => Object.assign(new Element('text'), { textContent: text }),
  };
  const panel = document.querySelector('#conflict-panel');
  panel.append(document.querySelector('#conflict-body'));
  for (const id of ['all-local', 'all-remote', 'apply', 'close']) {
    const button = new Element('button');
    ids.set(`#conflict-${id}`, button);
    panel.append(button);
  }
  const onboard = document.querySelector('#onboard-panel');
  for (const id of ['onboard-name', 'onboard-dest']) {
    const input = new Element('input');
    ids.set(`#${id}`, input);
    onboard.append(input);
  }
  for (const id of ['rename', 'clone-instead', 'cancel', 'check', 'run', 'close']) {
    const button = new Element('button');
    ids.set(`#onboard-${id}`, button);
    onboard.append(button);
  }
  let apply;
  const bridge = { core: { invoke: async (command, args) => {
    calls.push({ command, args });
    if (handlers[command]) return handlers[command](args);
    if (command === 'project_list') return registry;
    if (command === 'sync_status') return snapshot;
    if (command === 'settings_get') return { debounce_seconds: 20 };
    if (command === 'token_state') return {};
    if (command === 'conflict_view') return { files: [{ path: 'Assets/note.txt', conflict: true }] };
    if (command === 'conflict_apply') return apply(args);
    return false;
  } } };
  const clipboard = [];
  const navigator = { clipboard: { writeText: async text => { clipboard.push(text); } } };
  const context = vm.createContext({ document, navigator, window: { __TAURI__: bridge } });
  vm.runInContext(fs.readFileSync(`${__dirname}/app.js`, 'utf8'), context);
  await new Promise(resolve => setImmediate(resolve));
  return { context, calls, document, panel, onboard, clipboard, setApply: fn => { apply = fn; } };
}

function deferred() {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

test('applying shows progress, prevents duplicate invokes and keeps UI rendering', async () => {
  const a = await app();
  await a.context.openConflict('project-a');
  // Missing choices must still be rejected before invoking the backend.
  await a.context.applyConflict();
  assert.equal(a.calls.filter(c => c.command === 'conflict_apply').length, 0);
  a.context.chooseAll('remote');
  a.document.querySelector('#message').textContent = 'old error';
  const work = deferred();
  a.setApply(() => work.promise);
  const first = a.context.applyConflict();
  assert.match(a.document.querySelector('#conflict-progress').textContent, /適用しています/);
  assert.equal(a.panel.attributes['aria-busy'], 'true');
  assert.ok(a.panel.querySelectorAll('button, input').every(node => node.disabled));
  assert.equal(a.document.querySelector('#message').textContent, '');
  await a.context.applyConflict();
  await a.context.openConflict('project-b');
  assert.equal(a.calls.filter(c => c.command === 'conflict_apply').length, 1);
  assert.equal(a.calls.filter(c => c.command === 'conflict_view').length, 1);
  assert.equal(a.calls.find(c => c.command === 'conflict_apply').args.choices[0].take, 'remote');
  a.context.renderSync({ label: '要対応', detail: '', projects: [], notices: [] });
  assert.match(a.document.querySelector('#tray').textContent, /要対応/);
  work.resolve({ phase: 'synced', pushed: true });
  await first;
  assert.equal(a.panel.hidden, true);
  assert.equal(a.panel.attributes['aria-busy'], 'false');
  assert.ok(a.panel.querySelectorAll('button, input').every(node => !node.disabled));
  assert.equal(a.document.querySelector('#conflict-progress').textContent, '');
});

test('opening the conflict screen says it is loading until the view arrives', async () => {
  const view = deferred();
  const a = await app({ conflict_view: () => view.promise });
  a.context.renderSync({
    label: '要対応 1 件', detail: '', notices: [],
    projects: [{ name: 'p', path: '/p', state: 'paused-conflict', message: '' }],
  });
  const row = () => a.document.querySelector('#sync-states').children[0];
  const button = () => row().children.find(node => node.textContent === '競合を解決する');
  const opening = a.context.openConflict('/p');
  // Shown at once, before the backend answers, in the message and the row.
  assert.match(a.document.querySelector('#message').textContent, /読み込んでいます/);
  assert.match(texts(row()), /読み込んでいます/);
  assert.equal(button().disabled, true);
  // A second press while reading does not ask again.
  await a.context.openConflict('/p');
  assert.equal(a.calls.filter(c => c.command === 'conflict_view').length, 1);
  view.resolve({ files: [{ path: 'Assets/note.txt', conflict: true }] });
  await opening;
  assert.equal(a.panel.hidden, false);
  assert.doesNotMatch(a.document.querySelector('#message').textContent, /読み込んでいます/);
  assert.doesNotMatch(texts(row()), /読み込んでいます/);
  assert.equal(button().disabled, false);
});

test('a conflict screen that cannot be read replaces the loading text with the error', async () => {
  const a = await app({ conflict_view: () => Promise.reject(new Error('オンになっていません')) });
  await a.context.openConflict('/p');
  assert.match(a.document.querySelector('#message').textContent, /オンになっていません/);
  assert.doesNotMatch(a.document.querySelector('#message').textContent, /読み込んでいます/);
});

test('a failed or locked apply keeps choices and permits retry', async () => {
  const a = await app();
  await a.context.openConflict('project-a');
  a.context.chooseAll('local');
  a.setApply(() => Promise.reject(new Error('offline')));
  await a.context.applyConflict();
  assert.equal(a.panel.hidden, false);
  assert.match(a.document.querySelector('#message').textContent, /offline/);
  assert.equal(a.context.collectChoices()[0].take, 'local');
  a.setApply(() => ({ phase: 'locked', messages: ['他PCが編集中'] }));
  await a.context.applyConflict();
  assert.equal(a.panel.hidden, false);
  assert.match(a.document.querySelector('#message').textContent, /locked/);
  a.setApply(() => ({ phase: 'synced', pushed: true }));
  await a.context.applyConflict();
  assert.equal(a.panel.hidden, true);
  assert.doesNotMatch(a.document.querySelector('#message').textContent, /offline|locked/);
});

test('UTC and offset timestamps use the same local time, including another PC zone', async () => {
  const a = await app();
  const previous = process.env.TZ;
  try {
    process.env.TZ = 'Asia/Tokyo';
    const utc = a.context.formatLocalTime('2026-11-05T00:00:00Z');
    assert.equal(utc, a.context.formatLocalTime('2026-11-05T09:00:00+09:00'));
    assert.match(utc, /09:00:00/);
    process.env.TZ = 'America/Los_Angeles';
    const local = a.context.formatLocalTime('2026-11-05T00:00:00Z');
    assert.match(local, /16:00:00/);
    assert.notEqual(local, utc);
    assert.equal(a.context.formatLocalTime(null), '—');
    assert.equal(a.context.formatLocalTime('invalid'), '—');
  } finally {
    if (previous === undefined) delete process.env.TZ;
    else process.env.TZ = previous;
  }
});

test('a suspected Unity crash and an unavailable process check are shown', async () => {
  const a = await app();
  a.context.renderSync({
    label: '要対応 1 件',
    detail: '',
    projects: [
      { name: 'p', path: '/p', state: 'unity-crash-suspected', message: 'm', unity_process_check: 'ok' },
      { name: 'q', path: '/q', state: 'unity-running', message: '', unity_process_check: 'unavailable' },
    ],
    notices: [],
  });
  const items = a.document.querySelector('#sync-states').children;
  const texts = item => item.querySelectorAll('*').map(node => node.textContent).join('|');
  assert.match(texts(items[0]), /要確認（Unity の異常終了の疑い）/);
  assert.match(texts(items[1]), /プロセス確認は使えません（lockfile で判定中）/);
  assert.doesNotMatch(texts(items[0]), /プロセス確認は使えません/);
});

// Objects made inside the vm context have another realm's prototype.
function sameJson(actual, expected) {
  assert.equal(JSON.stringify(actual), JSON.stringify(expected));
}

function texts(node) {
  return node.querySelectorAll('*').map(child => child.textContent).join('|');
}

function plan(overrides = {}) {
  return {
    folder_name: 'avatar', repo_name: 'avatar', owner: 'alice', can_run: true,
    files: 9, bytes: 2048, lfs_files: 1, lfs_bytes: 1024, unity_version: '2022.3.22f1',
    integrity: { blocking: false, findings: [] }, stop_reasons: [], warnings: [],
    ignored: [{ path: 'Library/', kind: 'unity' }], leftovers: [],
    name_taken: null, alternative_name: null, ...overrides,
  };
}

test('rows offer import, copy, and resume by their onboard mode', async () => {
  const registry = { tray: { label: '停止中', detail: '' }, projects: [
    { name: 'a', path: '/a', onboard: 'onboard', switch_reason: '' },
    { name: 'b', path: '/b', onboard: 'copy', switch_reason: '' },
    { name: 'c', path: '/c', onboard: 'retry', switch_reason: '' },
    { name: 'd', path: '/d', onboard: '', switch_reason: '' },
  ] };
  const a = await app({ project_list: () => registry });
  const rows = a.document.querySelector('#projects').children;
  assert.match(texts(rows[0]), /取り込む…/);
  assert.match(texts(rows[1]), /コピーを作って取り込む…/);
  assert.match(texts(rows[2]), /続きから取り込む…/);
  assert.match(texts(rows[2]), /取り込みをやめる/);
  assert.doesNotMatch(texts(rows[3]), /取り込/);
});

test('the plan shows what is sent; one confirmation runs the import once', async () => {
  const work = deferred();
  const a = await app({
    onboard_plan: () => ({ mode: 'onboard', server_url: 'https://h/', suggested_dest: '/p/avatar', plan: plan() }),
    onboard_run: () => work.promise,
  });
  await a.context.openOnboard('/a');
  assert.equal(a.onboard.hidden, false);
  const body = texts(a.document.querySelector('#onboard-body'));
  assert.match(body, /送るファイル 9 件/);
  assert.match(body, /LFS 1 件/);
  assert.match(body, /Library\/（Unity が作り直すもの）/);
  assert.equal(a.document.querySelector('#onboard-run').disabled, false);
  const first = a.context.runOnboard();
  assert.ok(a.onboard.querySelectorAll('button, input').every(node => node.disabled));
  await a.context.runOnboard();
  assert.equal(a.calls.filter(c => c.command === 'onboard_run').length, 1);
  sameJson(a.calls.find(c => c.command === 'onboard_run').args, { path: '/a', repoName: 'avatar' });
  work.resolve({ status: 'done', message: '取り込みが終わりました。', leftovers: [] });
  await first;
  assert.equal(a.onboard.hidden, true);
  assert.match(a.document.querySelector('#message').textContent, /取り込みが終わりました/);
});

test('a stop or a taken name cannot be sent; another name re-plans', async () => {
  let names = [];
  const a = await app({
    onboard_plan: args => {
      names.push(args.repoName);
      return args.repoName === 'avatar-2'
        ? { mode: 'onboard', server_url: 'https://h/', suggested_dest: '/p/avatar-2', plan: plan({ repo_name: 'avatar-2' }) }
        : {
          mode: 'onboard', server_url: 'https://h/', suggested_dest: '/p/avatar',
          plan: plan({
            can_run: false, name_taken: { name: 'avatar' }, alternative_name: 'avatar-2',
            integrity: { blocking: true, findings: [{ severity: 'block', code: 'missing-meta', path: 'Assets/x', detail: 'd' }] },
          }),
        };
    },
  });
  await a.context.openOnboard('/a');
  assert.equal(a.document.querySelector('#onboard-run').disabled, true);
  assert.equal(a.document.querySelector('#onboard-choices').hidden, false);
  assert.match(texts(a.document.querySelector('#onboard-body')), /missing-meta: Assets\/x/);
  assert.match(texts(a.document.querySelector('#onboard-body')), /同じ名前のリポジトリ「avatar」/);
  await a.context.runOnboard();
  assert.equal(a.calls.filter(c => c.command === 'onboard_run').length, 0);
  a.document.querySelector('#onboard-rename').listeners.click();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(names, [null, 'avatar-2']);
  assert.equal(a.document.querySelector('#onboard-name').value, 'avatar-2');
  assert.equal(a.document.querySelector('#onboard-run').disabled, false);
  // A typed name must be checked again before sending.
  a.document.querySelector('#onboard-name').value = 'other';
  await a.context.runOnboard();
  assert.equal(a.calls.filter(c => c.command === 'onboard_run').length, 0);
  assert.match(a.document.querySelector('#message').textContent, /もう一度確認/);
});

test('copy mode sends the source, the destination, and the name', async () => {
  const a = await app({
    onboard_plan: () => ({ mode: 'copy', server_url: 'https://h/', suggested_dest: '/p/Real-Avatar', plan: plan({ repo_name: 'Real-Avatar' }) }),
    onboard_copy: () => ({ status: 'partial', message: '途中で止まりました', leftovers: ['.git'], plan: plan({ repo_name: 'Real-Avatar' }) }),
  });
  await a.context.openOnboard('/alcom/Real Avatar');
  assert.equal(a.document.querySelector('#onboard-dest-label').hidden, false);
  assert.equal(a.document.querySelector('#onboard-dest').value, '/p/Real-Avatar');
  await a.context.runOnboard();
  sameJson(a.calls.find(c => c.command === 'onboard_copy').args,
    { source: '/alcom/Real Avatar', dest: '/p/Real-Avatar', repoName: 'Real-Avatar' });
  assert.equal(a.onboard.hidden, false, 'a partial import stays open for a retry');
  assert.match(a.document.querySelector('#message').textContent, /残っているもの：\.git/);
});

test('a real folder that can start in place offers it next to the copy; others offer only the copy', async () => {
  const registry = { tray: { label: '停止中', detail: '' }, projects: [
    { name: 'r', path: '/alcom/MyWorld', onboard: 'copy', in_place: true, switch_reason: '' },
    { name: 'g', path: '/alcom/HasGit', onboard: 'copy', in_place: false, switch_reason: '' },
  ] };
  const a = await app({ project_list: () => registry });
  const rows = a.document.querySelector('#projects').children;
  assert.match(texts(rows[0]), /この場所で同期を始める…/);
  assert.match(texts(rows[0]), /コピーを作って取り込む…/);
  assert.doesNotMatch(texts(rows[1]), /この場所で同期を始める/);
  assert.match(texts(rows[1]), /コピーを作って取り込む…/);
});

test('the in-place screen lists what is written here and sends the in-place command once', async () => {
  const work = deferred();
  const asked = [];
  const a = await app({
    onboard_plan: args => {
      asked.push(args);
      return {
        mode: args.inPlace ? 'in-place' : 'copy', server_url: 'https://forgejo.example.test/', suggested_dest: '/p/MyWorld',
        plan: plan({ repo_name: args.repoName || 'MyWorld', in_place: Boolean(args.inPlace), writes: ['.git/（新しく作ります）', '.gitignore（新しく作ります）'] }),
      };
    },
    onboard_in_place: () => work.promise,
  });
  await a.context.openOnboard('/alcom/MyWorld', null, false, true);
  sameJson(asked[0], { path: '/alcom/MyWorld', repoName: null, inPlace: true });
  const body = texts(a.document.querySelector('#onboard-body'));
  assert.match(body, /このフォルダに書くもの/);
  assert.match(body, /\.git\/（新しく作ります）/);
  assert.match(body, /コピーを作らず/);
  assert.equal(a.document.querySelector('#onboard-dest-label').hidden, true);
  assert.match(a.document.querySelector('#onboard-run').textContent, /この場所で始める/);
  // Checking another name keeps the in-place mode.
  a.document.querySelector('#onboard-name').value = 'MyWorld-2';
  a.document.querySelector('#onboard-check').listeners.click();
  await new Promise(resolve => setImmediate(resolve));
  sameJson(asked[1], { path: '/alcom/MyWorld', repoName: 'MyWorld-2', inPlace: true });
  const first = a.context.runOnboard();
  await a.context.runOnboard();
  assert.equal(a.calls.filter(c => c.command === 'onboard_in_place').length, 1);
  assert.equal(a.calls.filter(c => c.command === 'onboard_run' || c.command === 'onboard_copy').length, 0);
  sameJson(a.calls.find(c => c.command === 'onboard_in_place').args, { path: '/alcom/MyWorld', repoName: 'MyWorld-2' });
  work.resolve({ status: 'done', message: 'この場所で同期を始めました。', leftovers: [] });
  await first;
  assert.equal(a.onboard.hidden, true);
  assert.match(a.document.querySelector('#message').textContent, /この場所で同期を始めました/);
});

test('an in-place start that stops halfway reopens the same folder to continue', async () => {
  const modes = [];
  const a = await app({
    onboard_plan: args => {
      modes.push(args.inPlace);
      return { mode: args.inPlace ? 'in-place' : 'retry', server_url: 'https://h/', suggested_dest: '/p/MyWorld', plan: plan({ repo_name: 'MyWorld' }) };
    },
    onboard_in_place: () => ({ status: 'partial', path: '/alcom/MyWorld', message: '途中で止まりました', leftovers: ['.git', '.gitignore'] }),
  });
  await a.context.openOnboard('/alcom/MyWorld', null, false, true);
  await a.context.runOnboard();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(modes, [true, false], 'the reopened screen is the retry of that folder');
  assert.equal(a.onboard.hidden, false);
  assert.match(a.document.querySelector('#message').textContent, /残っているもの：\.git、\.gitignore/);
});

test('list ② clones into the default folder and shows the ALCOM step', async () => {
  const a = await app({
    server_projects: () => ({ clone_root: '/Users/user/vcc-git-sync-projects', projects: [
      { repo: { name: 'avatar', updated_at: '2026-12-01T00:00:00Z', size_kb: 25 }, created_by: 'pc-a', created_at: '2026-12-01T00:00:00Z' },
    ], here: [], warnings: [] }),
    server_clone: () => ({ status: 'done', message: '復元まで終わりました。', path: '/Users/user/vcc-git-sync-projects/avatar', alcom_hint: 'ALCOM を開いて「既存のプロジェクトを追加」', enabled: true }),
  });
  await a.context.loadServer();
  const row = a.document.querySelector('#server-projects').children[0];
  const dest = row.querySelectorAll('*').find(node => node.tagName === 'input');
  assert.equal(dest.value, '/Users/user/vcc-git-sync-projects/avatar');
  await a.context.cloneServer('avatar', dest.value);
  assert.match(a.document.querySelector('#message').textContent, /復元まで終わりました/);
  sameJson(a.calls.find(c => c.command === 'server_clone').args,
    { repoName: 'avatar', dest: '/Users/user/vcc-git-sync-projects/avatar' });
  const result = texts(a.document.querySelector('#clone-result'));
  assert.match(result, /既存のプロジェクトを追加/);
  assert.match(result, /同期をオンにしました/);
  await a.context.copyText('/Users/user/vcc-git-sync-projects/avatar');
  assert.deepEqual(a.clipboard, ['/Users/user/vcc-git-sync-projects/avatar']);
  assert.equal(a.context.joinPath('C:\\Users\\user\\vcc-git-sync-projects', 'avatar'),
    'C:\\Users\\user\\vcc-git-sync-projects\\avatar');
});

test('a copy that stops halfway continues from the copy, keeping the message', async () => {
  const planned = [];
  const a = await app({
    onboard_plan: args => {
      planned.push(args.path);
      return args.path === '/p/Real-Avatar'
        ? { mode: 'retry', server_url: 'https://h/', suggested_dest: '/p/Real-Avatar', plan: plan({ repo_name: 'Real-Avatar', leftovers: ['.git'] }) }
        : { mode: 'copy', server_url: 'https://h/', suggested_dest: '/p/Real-Avatar', plan: plan({ repo_name: 'Real-Avatar' }) };
    },
    onboard_copy: () => ({ status: 'partial', path: '/p/Real-Avatar', steps: ['copy', 'init'], message: '途中で止まりました', leftovers: ['.git'] }),
    onboard_run: () => ({ status: 'done', message: '終わりました', leftovers: [] }),
  });
  await a.context.openOnboard('/alcom/Real Avatar');
  await a.context.runOnboard();
  sameJson(planned, ['/alcom/Real Avatar', '/p/Real-Avatar']);
  assert.match(a.document.querySelector('#message').textContent, /途中で止まりました/);
  assert.match(texts(a.document.querySelector('#onboard-body')), /前回の取り込みで残っているもの/);
  await a.context.runOnboard();
  sameJson(a.calls.filter(c => c.command === 'onboard_copy').length, 1);
  sameJson(a.calls.find(c => c.command === 'onboard_run').args, { path: '/p/Real-Avatar', repoName: 'Real-Avatar' });
});

test('the destination follows the project unless edited by hand', async () => {
  const a = await app({
    onboard_plan: args => ({
      mode: 'copy', server_url: 'https://h/',
      suggested_dest: `/p/${args.path.split('/').pop()}-${args.repoName || 'x'}`,
      plan: plan({ repo_name: args.repoName || 'x' }),
    }),
  });
  const dest = a.document.querySelector('#onboard-dest');
  await a.context.openOnboard('/alcom/A');
  assert.equal(dest.value, '/p/A-x');
  await a.context.openOnboard('/alcom/A', 'y');
  assert.equal(dest.value, '/p/A-y', 'an untouched proposal follows the name');
  dest.value = '/mine';
  await a.context.openOnboard('/alcom/A', 'z');
  assert.equal(dest.value, '/mine', 'a hand edit stays');
  a.document.querySelector('#onboard-close').listeners.click();
  await a.context.openOnboard('/alcom/B');
  assert.equal(dest.value, '/p/B-x', 'another project gets its own proposal');
});

test('cloning the taken name locks the screen, uses the field, then closes it', async () => {
  const work = deferred();
  const a = await app({
    onboard_plan: () => ({
      mode: 'onboard', server_url: 'https://h/', suggested_dest: '/p/avatar',
      plan: plan({ can_run: false, name_taken: { name: 'avatar' }, alternative_name: 'avatar-2' }),
    }),
    server_clone: () => work.promise,
    server_projects: () => { throw new Error('list down'); },
  });
  await a.context.openOnboard('/a');
  assert.equal(a.document.querySelector('#onboard-dest-label').hidden, false);
  a.document.querySelector('#onboard-dest').value = '/elsewhere/avatar';
  a.document.querySelector('#onboard-clone-instead').listeners.click();
  assert.ok(a.onboard.querySelectorAll('button, input').every(node => node.disabled));
  sameJson(a.calls.find(c => c.command === 'server_clone').args, { repoName: 'avatar', dest: '/elsewhere/avatar' });
  work.resolve({ status: 'done', message: 'clone しました。', path: '/elsewhere/avatar', alcom_hint: 'ALCOM', enabled: true });
  for (let i = 0; i < 5; i += 1) await new Promise(resolve => setImmediate(resolve));
  assert.equal(a.onboard.hidden, true);
  const text = a.document.querySelector('#message').textContent;
  assert.match(text, /clone しました/, 'a failed list refresh does not hide the result');
  assert.match(text, /読み直せませんでした/);
});

test('stopping an import closes its open screen and waits while one runs', async () => {
  const work = deferred();
  const a = await app({
    onboard_plan: () => ({ mode: 'retry', server_url: 'https://h/', suggested_dest: '/p/a', plan: plan() }),
    onboard_run: () => work.promise,
    onboard_abandon: () => ({ status: 'abandoned', message: 'やめました', leftovers: ['.git'] }),
  });
  await a.context.openOnboard('/a');
  const running = a.context.runOnboard();
  await a.context.abandonOnboard('/a');
  assert.equal(a.calls.filter(c => c.command === 'onboard_abandon').length, 0);
  work.resolve({ status: 'partial', path: '/a', message: '途中', leftovers: [] });
  await running;
  await a.context.abandonOnboard('/a');
  assert.equal(a.onboard.hidden, true);
  assert.match(a.document.querySelector('#message').textContent, /やめました/);
});

// ---- 同期して Unity を起動 and the open-unsynced recovery ----

function status(overrides = {}) {
  return { name: 'p', path: '/p', state: 'idle', message: '', unity_process_check: 'ok', ...overrides };
}

function buttons(node) {
  return node.querySelectorAll('*').filter(child => child.tagName === 'button');
}

function button(node, label) {
  return buttons(node).find(child => child.textContent === label);
}

test('rows offer the launch, the recovery, or what to do after a crash by state', async () => {
  const a = await app();
  a.context.renderSync({ label: '', detail: '', notices: [], projects: [
    status({ path: '/idle' }),
    status({ path: '/open', state: 'paused-open-unsynced' }),
    status({ path: '/crash', state: 'unity-crash-suspected', message: 'lockfile' }),
    status({ path: '/conflict', state: 'paused-conflict' }),
    status({ path: '/running', state: 'unity-running' }),
  ] });
  const [idle, open, crash, conflict, running] = a.document.querySelector('#sync-states').children;
  assert.ok(button(idle, '同期して Unity を起動'));
  assert.ok(button(open, '復帰の操作を選ぶ…'));
  assert.match(texts(open), /同期をやり直す」か「この状態を記録する/);
  assert.match(texts(crash), /一度開き、Unity を普通に閉じて/);
  assert.ok(button(crash, 'フォルダを開く'));
  for (const row of [open, crash, conflict, running]) {
    assert.equal(button(row, '同期して Unity を起動'), undefined, texts(row));
  }
  button(crash, 'フォルダを開く').listeners.click();
  await new Promise(resolve => setImmediate(resolve));
  sameJson(a.calls.find(c => c.command === 'folder_open').args, { path: '/crash' });
});

test('the launch runs once, shows that it waits, and reports why Unity did not start', async () => {
  const work = deferred();
  const snap = { label: '', detail: '', notices: [], projects: [status({ path: '/a' }), status({ path: '/b' })] };
  const a = await app({ sync_status: () => snap, unity_launch: () => work.promise });
  a.context.renderSync(snap);
  const first = a.context.launchUnity('/a');
  await a.context.launchUnity('/a');
  await a.context.launchUnity('/b');
  assert.equal(a.calls.filter(c => c.command === 'unity_launch').length, 1);
  sameJson(a.calls.find(c => c.command === 'unity_launch').args, { path: '/a' });
  // A redraw while it runs keeps the wait text and the disabled buttons.
  a.context.renderSync(snap);
  const rows = a.document.querySelector('#sync-states').children;
  assert.match(texts(rows[0]), /取得と送信が終わるまでお待ちください/);
  assert.doesNotMatch(texts(rows[1]), /お待ちください/);
  assert.ok(rows.every(row => buttons(row).every(node => node.disabled)));
  work.resolve({ launched: false, reason: 'サーバーに届かないため、最新にできませんでした。（offline）', editor: '/u', report: {} });
  await first;
  assert.match(a.document.querySelector('#message').textContent, /Unity は起動していません。サーバーに届かない/);
  const after = a.document.querySelector('#sync-states').children;
  assert.ok(after.every(row => buttons(row).every(node => !node.disabled)));
  assert.doesNotMatch(texts(after[0]), /お待ちください/);

  const b = await app({ unity_launch: () => ({ launched: true, reason: '', editor: '/Hub/Unity', report: {} }) });
  await b.context.launchUnity('/a');
  assert.match(b.document.querySelector('#message').textContent, /Unity を起動しました（\/Hub\/Unity）/);
  const c = await app({ unity_launch: () => Promise.reject('Unity 2022.3.22f1 が /Hub にありません。') });
  await c.context.launchUnity('/a');
  assert.match(c.document.querySelector('#message').textContent, /起動していません。Unity 2022\.3\.22f1 が/);
});

test('the recovery shows the changes, runs one choice once, and stays open on a refusal', async () => {
  const work = deferred();
  let reply = () => work.promise;
  const a = await app({
    recover_view: () => ({ open_unsynced: true, unity_open: true, preview: '', changes: ['?? Assets/new.txt'], more_changes: 2 }),
    recover_apply: args => reply(args),
  });
  await a.context.openRecover('/p');
  const panel = a.document.querySelector('#recover-panel');
  assert.equal(panel.hidden, false);
  const body = texts(a.document.querySelector('#recover-body'));
  assert.match(body, /\?\? Assets\/new\.txt/);
  assert.match(body, /ほか 2 件/);
  assert.match(body, /Unity が開いています/);
  // Refused while Unity is open: the panel stays and says so.
  reply = () => Promise.reject('Unity が開いています。Unity を閉じてから、もう一度押してください。');
  await a.context.applyRecover('retry');
  assert.equal(panel.hidden, false);
  assert.match(a.document.querySelector('#message').textContent, /Unity を閉じてから/);
  assert.equal(a.document.querySelector('#recover-retry').disabled, false);
  // One choice runs once; the others wait.
  reply = () => work.promise;
  const first = a.context.applyRecover('record');
  assert.equal(panel.attributes['aria-busy'], 'true');
  assert.ok(['#recover-retry', '#recover-record', '#recover-close']
    .every(id => a.document.querySelector(id).disabled));
  assert.match(a.document.querySelector('#recover-progress').textContent, /記録しています/);
  await a.context.applyRecover('retry');
  await a.context.launchUnity('/p');
  await a.context.openRecover('/p');
  assert.equal(a.calls.filter(c => c.command === 'recover_apply').length, 2);
  assert.equal(a.calls.filter(c => c.command === 'unity_launch').length, 0);
  sameJson(a.calls.filter(c => c.command === 'recover_apply')[1].args, { path: '/p', choice: 'record' });
  work.resolve({ phase: 'pending-push', committed: true, messages: [] });
  await first;
  assert.equal(panel.hidden, true);
  assert.match(a.document.querySelector('#message').textContent, /記録しました。自動同期に戻り/);
  assert.equal(a.document.querySelector('#recover-progress').textContent, '');
});

test('a retry that is still interrupted keeps the panel; one that finished closes it', async () => {
  let reply = { phase: 'open-unsynced', messages: ['同期の途中で Unity が開かれました。'] };
  const a = await app({
    recover_view: () => ({ open_unsynced: true, unity_open: false, preview: '', changes: [], more_changes: 0 }),
    recover_apply: () => reply,
  });
  await a.context.openRecover('/p');
  assert.match(texts(a.document.querySelector('#recover-body')), /未記録の変更はありません/);
  await a.context.applyRecover('retry');
  assert.equal(a.document.querySelector('#recover-panel').hidden, false);
  assert.match(a.document.querySelector('#message').textContent, /復帰は完了していません/);
  reply = { phase: 'synced', messages: [] };
  await a.context.applyRecover('retry');
  assert.equal(a.document.querySelector('#recover-panel').hidden, true);
  assert.match(a.document.querySelector('#message').textContent, /最新になりました/);
});

test('the Unity location is loaded and saved with the other settings', async () => {
  const a = await app({ settings_get: () => ({ debounce_seconds: 20, unity_path: '/Applications/Unity/Hub/Editor' }) });
  await a.context.loadSettings();
  assert.equal(a.document.querySelector('#set-unity-path').value, '/Applications/Unity/Hub/Editor');
  a.document.querySelector('#set-unity-path').value = '  /opt/Unity/Editor/Unity ';
  await a.document.querySelector('#settings-save').listeners.click();
  assert.equal(a.calls.find(c => c.command === 'settings_set').args.settings.unity_path, '/opt/Unity/Editor/Unity');
});

// ---- §10A.5 switch off / on and §10A.6 moved folders ----

async function settle() {
  for (let i = 0; i < 5; i += 1) await new Promise(resolve => setImmediate(resolve));
}

const listed = { tray: { label: '同期オン 1 件', detail: '' }, projects: [] };

test('turning off with unsent commits asks; a failed send keeps it on; keep stops', async () => {
  const modes = [];
  const replies = {
    ask: { state: 'choose', path: '/a', unpushed: 2, conflict: false, last_commit_at: '2026-12-01T20:47:05+09:00', message: 'このPCに未送信の変更が 2 件あります。' },
    push: { state: 'failed', path: '/a', unpushed: 2, conflict: false, message: '送信できなかったので、オンのままです（offline）。' },
    keep: { state: 'off', path: '/a', unpushed: 2, message: '同期をオフにしました。未送信 2 件はこのPCの main に残しています（送っていません）。' },
  };
  const a = await app({
    project_list: () => ({ ...listed, projects: [{ name: 'a', path: '/a', can_disable: true, switch_reason: '' }] }),
    project_switch_off: args => { modes.push(args.mode); return { result: replies[args.mode], registry: listed }; },
  });
  const row = a.document.querySelector('#projects').children[0];
  button(row, 'オフにする').listeners.click();
  await settle();
  const panel = a.document.querySelector('#switch-off-panel');
  assert.equal(panel.hidden, false);
  assert.match(a.document.querySelector('#switch-off-text').textContent, /未送信の変更が 2 件/);
  // The last commit's time is shown like the conflict screen and the notices.
  const shown = `このPCに未送信の変更が 2 件あります（最終：${a.context.formatLocalTime(replies.ask.last_commit_at)}）。`;
  assert.equal(a.document.querySelector('#switch-off-text').textContent, shown);
  assert.equal(a.document.querySelector('#message').textContent, shown);
  assert.doesNotMatch(shown, /T20:47|\+09:00|—/);
  assert.equal(a.document.querySelector('#switch-off-push').disabled, false);
  await a.document.querySelector('#switch-off-push').listeners.click();
  assert.equal(panel.hidden, false, 'a failed send keeps the question open');
  assert.match(a.document.querySelector('#switch-off-text').textContent, /オンのまま/);
  await a.document.querySelector('#switch-off-keep').listeners.click();
  assert.equal(panel.hidden, true);
  assert.match(a.document.querySelector('#message').textContent, /未送信 2 件はこのPCの main に残しています/);
  sameJson(modes, ['ask', 'push', 'keep']);
  const call = a.calls.find(c => c.command === 'project_switch_off');
  assert.equal(call.args.path, '/a');
  assert.equal(a.calls.filter(c => c.command === 'project_disable').length, 0);
});

test('the switch-off question from the tray shows the last commit in local time with the zone', async () => {
  const a = await app();
  const previous = process.env.TZ;
  try {
    process.env.TZ = 'Asia/Tokyo';
    a.context.openSwitchOff({
      state: 'choose', path: '/a', unpushed: 1, conflict: false,
      last_commit_at: '2026-12-01T20:47:05+09:00', message: 'このPCに未送信の変更が 1 件あります。',
    });
    assert.equal(
      a.document.querySelector('#switch-off-text').textContent,
      'このPCに未送信の変更が 1 件あります（最終：2026/12/01 20:47:05 JST）。',
    );
    a.context.openSwitchOff({ state: 'failed', path: '/a', unpushed: 1, conflict: false, last_commit_at: '2026-12-01T20:47:05+09:00', message: '送信できなかったので、オンのままです（offline）。' });
    assert.equal(a.document.querySelector('#switch-off-text').textContent, '送信できなかったので、オンのままです（offline）。');
  } finally {
    if (previous === undefined) delete process.env.TZ;
    else process.env.TZ = previous;
  }
});

test('cancel keeps the switch on; a paused conflict cannot send first; busy blocks repeats', async () => {
  const work = deferred();
  const a = await app({ project_switch_off: () => work.promise });
  a.context.openSwitchOff({ path: '/a', conflict: true, message: '未送信 1 件' });
  assert.equal(a.document.querySelector('#switch-off-push').disabled, true);
  assert.match(a.document.querySelector('#switch-off-text').textContent, /競合で一時停止中/);
  const first = a.document.querySelector('#switch-off-keep').listeners.click();
  await a.document.querySelector('#switch-off-keep').listeners.click();
  a.document.querySelector('#switch-off-cancel').listeners.click();
  assert.equal(a.document.querySelector('#switch-off-panel').hidden, false, 'cannot cancel while running');
  assert.equal(a.calls.filter(c => c.command === 'project_switch_off').length, 1);
  work.resolve({ result: { state: 'off', path: '/a', message: 'オフにしました' }, registry: listed });
  await first;
  a.context.openSwitchOff({ path: '/b', conflict: false, message: '未送信 1 件' });
  assert.equal(a.document.querySelector('#switch-off-push').disabled, false);
  a.document.querySelector('#switch-off-cancel').listeners.click();
  assert.equal(a.document.querySelector('#switch-off-panel').hidden, true);
  assert.match(a.document.querySelector('#message').textContent, /オンのまま/);
  assert.equal(a.calls.filter(c => c.command === 'project_switch_off').length, 1);
});

test('turning on resumes through the service and shows a saved conflict', async () => {
  const a = await app({
    project_list: () => ({ ...listed, projects: [{ name: 'a', path: '/a', switch_enabled: true, switch_reason: '' }] }),
    project_switch_on: () => ({ result: { message: '競合として退避しました' }, registry: listed }),
  });
  button(a.document.querySelector('#projects').children[0], 'オンにする').listeners.click();
  await settle();
  assert.equal(a.calls.filter(c => c.command === 'project_switch_on').length, 1);
  assert.equal(a.calls.filter(c => c.command === 'project_enable').length, 0);
  assert.match(a.document.querySelector('#message').textContent, /競合として退避しました/);
});

test('a missing folder offers a new location by path, and empty input is refused', async () => {
  const a = await app({
    project_list: () => ({ ...listed, projects: [{
      name: 'a', path: '/old/a', can_relocate: true, can_remove: true,
      list_label: '一時停止（フォルダなし）', switch_reason: '新しい場所を指定',
    }] }),
    project_relocate: () => ({ result: { message: '新しい場所を記録しました。' }, registry: listed }),
  });
  const row = a.document.querySelector('#projects').children[0];
  assert.match(texts(row), /一時停止（フォルダなし）/);
  assert.ok(button(row, '設定から外す'));
  const input = row.querySelectorAll('*').find(node => node.className === 'relocate');
  button(row, '新しい場所を指定').listeners.click();
  await settle();
  assert.equal(a.calls.filter(c => c.command === 'project_relocate').length, 0);
  assert.match(a.document.querySelector('#message').textContent, /パスを入力/);
  input.value = ' /new/a ';
  button(row, '新しい場所を指定').listeners.click();
  await settle();
  const call = a.calls.find(c => c.command === 'project_relocate');
  assert.equal(call.args.path, '/old/a');
  assert.equal(call.args.newPath, '/new/a');
  assert.match(a.document.querySelector('#message').textContent, /新しい場所を記録しました/);
});

test('a missing folder in the sync state reads as paused', async () => {
  const a = await app();
  a.context.renderSync({ label: '要対応 1 件', detail: '', notices: [], projects: [
    { name: 'a', path: '/a', state: 'paused-missing', message: 'm', unity_process_check: 'ok' },
  ] });
  assert.match(texts(a.document.querySelector('#sync-states').children[0]), /一時停止（フォルダなし）/);
  // The folder is gone: no launch button (#29 x #31).
  assert.equal(button(a.document.querySelector('#sync-states').children[0], '同期して Unity を起動'), undefined);
});

test('the token form sends the http allowance and shows the unencrypted note', async () => {
  const a = await app({
    token_register: () => ({
      server_url: 'http://192.168.1.20:3000/', username: 'vcc', registered: true,
      transport: 'lan-http', plain_http_allowed: false,
      unencrypted_note: 'この接続は暗号化されていません。家の LAN や VPN の中だけで使ってください。',
    }),
  });
  a.document.querySelector('#token-url').value = '  http://192.168.1.20:3000  ';
  a.document.querySelector('#token-user').value = ' vcc ';
  a.document.querySelector('#token-value').value = 'tok-0123456789';
  a.document.querySelector('#token-allow-http').checked = true;
  await a.document.querySelector('#token-save').listeners.click();
  const call = a.calls.find(c => c.command === 'token_register');
  assert.equal(call.args.serverUrl, 'http://192.168.1.20:3000');
  assert.equal(call.args.username, 'vcc');
  assert.equal(call.args.allowPlainHttp, true);
  assert.equal(call.args.token, 'tok-0123456789');
  assert.match(a.document.querySelector('#token-state').textContent, /暗号化されていません/);
  assert.match(a.document.querySelector('#message').textContent, /暗号化されていません/);
  assert.equal(a.document.querySelector('#token-value').value, '');
  assert.equal(a.document.querySelector('#token-allow-http').checked, false);
});

test('the server address and passphrase register this PC and the passphrase is cleared', async () => {
  const a = await app({
    token_pair: () => ({
      server_url: 'http://192.168.1.20:3000/', username: 'vcc', registered: true,
      transport: 'lan-http', plain_http_allowed: false,
      unencrypted_note: 'この接続は暗号化されていません。',
      token_name: 'vcc-git-sync-pc-a',
      check: { reachable: true, token_valid: true, can_create_repository: true, root_url_status: 'ok', problems: [], notes: [] },
    }),
  });
  a.document.querySelector('#pair-url').value = ' http://192.168.1.20:3000 ';
  a.document.querySelector('#pair-value').value = 'abcde-fghjk';
  await a.document.querySelector('#pair-save').listeners.click();
  const call = a.calls.find(c => c.command === 'token_pair');
  assert.equal(call.args.serverUrl, 'http://192.168.1.20:3000');
  // Sent as typed; the backend normalizes it. No user name: the default.
  assert.equal(call.args.passphrase, 'abcde-fghjk');
  assert.equal(call.args.username, null);
  assert.equal(call.args.allowPlainHttp, false);
  assert.equal(a.calls.filter(c => c.command === 'token_register' || c.command === 'token_connect').length, 0);
  assert.equal(a.document.querySelector('#pair-value').value, '');
  assert.equal(a.document.querySelector('#pair-url').value, 'http://192.168.1.20:3000/');
  assert.equal(a.document.querySelector('#token-user').value, 'vcc');
  const text = a.document.querySelector('#message').textContent;
  assert.match(text, /vcc-git-sync-pc-a/);
  assert.match(text, /合言葉はもう要りません/);
  assert.match(text, /暗号化されていません/);
  assert.doesNotMatch(text, /abcde/i);
  assert.match(a.document.querySelector('#token-state').textContent, /アドレスの設定も合っています/);
});

test('a refused passphrase is cleared, the reason is shown, and a user name is passed on', async () => {
  const a = await app({
    token_pair: () => { throw '合言葉が違うか、期限が切れています（401）。'; },
  });
  a.document.querySelector('#pair-url').value = 'http://192.168.1.20:3000/';
  a.document.querySelector('#pair-user').value = ' alice ';
  a.document.querySelector('#pair-value').value = 'ABCDE-FGHJK';
  a.document.querySelector('#token-allow-http').checked = true;
  await a.document.querySelector('#pair-save').listeners.click();
  const call = a.calls.find(c => c.command === 'token_pair');
  assert.equal(call.args.username, 'alice');
  assert.equal(call.args.allowPlainHttp, true);
  assert.equal(a.document.querySelector('#pair-value').value, '');
  assert.match(a.document.querySelector('#message').textContent, /期限が切れています/);
});

test('the connection string field registers in one paste and is cleared', async () => {
  const a = await app({
    token_connect: () => ({
      server_url: 'http://192.168.1.20:3000/', username: 'alice', registered: true,
      transport: 'lan-http', plain_http_allowed: false,
      check: { reachable: true, token_valid: true, can_create_repository: true, root_url_status: 'ok', problems: [], notes: [] },
    }),
  });
  a.document.querySelector('#connect-value').value = '\n vccsync1:eyJ2IjoxfQ \n';
  a.document.querySelector('#token-allow-http').checked = true;
  await a.document.querySelector('#connect-save').listeners.click();
  const call = a.calls.find(c => c.command === 'token_connect');
  // Sent as pasted; the backend trims it.
  assert.equal(call.args.connection, '\n vccsync1:eyJ2IjoxfQ \n');
  assert.equal(call.args.allowPlainHttp, true);
  assert.equal(a.calls.filter(c => c.command === 'token_register').length, 0);
  assert.equal(a.document.querySelector('#connect-value').value, '');
  assert.equal(a.document.querySelector('#token-url').value, 'http://192.168.1.20:3000/');
  assert.equal(a.document.querySelector('#token-user').value, 'alice');
  assert.match(a.document.querySelector('#message').textContent, /接続の文字列で登録しました/);
  assert.match(a.document.querySelector('#token-state').textContent, /アドレスの設定も合っています/);
});

test('a refused connection string is cleared and the reason is shown', async () => {
  const a = await app({
    token_connect: () => { throw '接続の文字列が壊れています。'; },
  });
  a.document.querySelector('#connect-value').value = 'vccsync1:broken';
  await a.document.querySelector('#connect-save').listeners.click();
  assert.equal(a.document.querySelector('#connect-value').value, '');
  assert.match(a.document.querySelector('#message').textContent, /壊れています/);
});

test('the connection string for another PC is copied, not shown', async () => {
  const a = await app({ token_connection_string: () => 'vccsync1:eyJ2IjoxfQ' });
  await a.document.querySelector('#connect-copy').listeners.click();
  assert.deepEqual(a.clipboard, ['vccsync1:eyJ2IjoxfQ']);
  const text = a.document.querySelector('#message').textContent;
  assert.match(text, /コピーしました/);
  assert.match(text, /秘密/);
  assert.doesNotMatch(text, /vccsync1:/);
});

test('an import that could not protect main shows the warning with the result', () => {
  const a = { context: null };
  return app().then((x) => {
    a.context = x.context;
    const text = a.context.reportText({
      message: '取り込みが終わりました。',
      leftovers: [],
      warnings: ['main の保護をかけられませんでした（403）。'],
    });
    assert.match(text, /取り込みが終わりました/);
    assert.match(text, /注意：main の保護をかけられませんでした/);
  });
});

test('the token state lists what the registration check found', async () => {
  const a = await app();
  a.context.renderToken({
    server_url: 'https://forgejo.example.test/', username: 'alice', registered: true,
    check: {
      reachable: true, token_valid: true, can_create_repository: false,
      problems: ['トークンに user の読み書きの権限がありません。'],
      notes: ['repository の書き込みの権限は確かめられませんでした'],
    },
  });
  const text = a.document.querySelector('#token-state').textContent;
  assert.match(text, /登録済み/);
  assert.match(text, /要対応：トークンに user の読み書きの権限がありません/);
  assert.match(text, /未確認：repository の書き込み/);
  a.context.renderToken({
    registered: true,
    check: { reachable: true, token_valid: true, can_create_repository: true, problems: [], notes: [] },
  });
  assert.match(a.document.querySelector('#token-state').textContent, /権限があることを確かめました/);
});

test('the token state shows ROOT_URL match, mismatch, and unknown clearly', async () => {
  const mismatchMsg = 'サーバーの設定では、このサーバーのアドレスは http://192.168.1.20:3000/ ですが、この PC は http://100.64.0.10:3000/ でつないでいます。このままでは、大きなファイル（画像や音声など）の送信が失敗します。サーバーの server/.env の FORGEJO_ROOT_URL を http://100.64.0.10:3000/ にして、docker compose up -d し直してください。';
  const a = await app({
    token_register: () => ({
      server_url: 'http://100.64.0.10:3000/',
      username: 'vcc',
      registered: true,
      transport: 'lan-http',
      plain_http_allowed: false,
      check: {
        reachable: true,
        token_valid: true,
        can_create_repository: true,
        root_url_status: 'mismatch',
        server_root_url: 'http://192.168.1.20:3000/',
        problems: [mismatchMsg],
        notes: [],
      },
    }),
  });
  a.document.querySelector('#token-url').value = 'http://100.64.0.10:3000/';
  a.document.querySelector('#token-user').value = 'vcc';
  a.document.querySelector('#token-value').value = 'tok-0123456789';
  await a.document.querySelector('#token-save').listeners.click();
  const mismatchText = a.document.querySelector('#token-state').textContent;
  assert.match(mismatchText, /要対応：サーバーの設定では、このサーバーのアドレスは http:\/\/192\.168\.1\.20:3000\//);
  assert.match(mismatchText, /FORGEJO_ROOT_URL/);
  assert.doesNotMatch(mismatchText, /アドレスの設定も合っています/);
  assert.match(a.document.querySelector('#message').textContent, /直すところがあります/);

  // Match adds the short confirmation.
  a.context.renderToken({
    registered: true,
    check: {
      reachable: true,
      token_valid: true,
      can_create_repository: true,
      root_url_status: 'ok',
      server_root_url: 'http://100.64.0.10:3000/',
      problems: [],
      notes: [],
    },
  });
  const okText = a.document.querySelector('#token-state').textContent;
  assert.match(okText, /権限があることを確かめました/);
  assert.match(okText, /サーバーのアドレスの設定も合っています/);

  // Unknown does not claim a match and notes it could not be verified.
  a.context.renderToken({
    registered: true,
    check: {
      reachable: true,
      token_valid: true,
      can_create_repository: true,
      root_url_status: 'unknown',
      server_root_url: null,
      problems: [],
      notes: ['サーバーのアドレスの設定（FORGEJO_ROOT_URL）は確かめられませんでした。'],
    },
  });
  const unknownText = a.document.querySelector('#token-state').textContent;
  assert.match(unknownText, /確かめられませんでした/);
  assert.doesNotMatch(unknownText, /アドレスの設定も合っています/);
});

test('a project row caught busy at startup refreshes automatically once sync settles', async () => {
  const busyRow = {
    name: 'avatar', path: '/p', source_label: 'ALCOM', list_label: '同期オン（常駐アプリで自動同期）',
    enabled: true, switch_enabled: false, can_disable: false, can_relocate: false, can_remove: false,
    onboard: '', switch_reason: 'Unity が開いているか、Git の操作が途中です。切り替えません。',
  };
  const readyRow = {
    ...busyRow,
    can_disable: true,
    switch_reason: 'オフにすると自動同期だけ止まります。ファイルもサーバーのデータも消えません。',
  };
  let listCount = 0;
  const a = await app({
    project_list: () => {
      listCount += 1;
      return {
        tray: { label: '同期オン 1 件', detail: '一覧の監視中' },
        message: 'ALCOM の一覧を読み込みました。',
        projects: [listCount === 1 ? busyRow : readyRow],
      };
    },
    sync_status: () => ({
      label: '確認中 1 件', detail: '同期を始めています', notices: [],
      projects: [{ name: 'avatar', path: '/p', state: 'starting', message: '' }],
    }),
  });
  const buttons = () => a.document.querySelector('#projects').querySelectorAll('button').map(b => b.textContent);
  assert.deepEqual(buttons(), []);
  a.document.querySelector('#message').textContent = '作業メッセージを維持';

  // Initial sync finishes -> UI refreshes the project list silently without
  // clobbering the tray text or the status message.
  a.context.renderSync({
    label: '同期済み 1 件', detail: '変更はありません', notices: [],
    projects: [{ name: 'avatar', path: '/p', state: 'idle', message: '' }],
  });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(listCount, 2);
  assert.deepEqual(buttons(), ['オフにする']);
  assert.equal(a.document.querySelector('#message').textContent, '作業メッセージを維持');
  assert.match(a.document.querySelector('#tray').textContent, /同期済み 1 件/);

  // Repeated idle ticks do not keep re-calling project_list.
  a.context.renderSync({
    label: '同期済み 1 件', detail: '変更はありません', notices: [],
    projects: [{ name: 'avatar', path: '/p', state: 'idle', message: '' }],
  });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(listCount, 2);
});


