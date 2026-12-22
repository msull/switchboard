// The page's pure parts, run with `node --test web/app.test.js` (the
// host's test suite runs it when node is installed).
'use strict';

const test = require('node:test');
const assert = require('node:assert');
const page = require('./app.js');

test('the fragment carries the invite, or nothing', () => {
  assert.deepStrictEqual(
    page.parseFragment('#code=ABCD2345&key=AB12&id=17A9B824-AC51-47DC-A96A-C2B9E69C85B4'),
    { code: 'ABCD2345', key: 'ab12', id: '17a9b824-ac51-47dc-a96a-c2b9e69c85b4' },
  );
  assert.strictEqual(page.parseFragment(''), null);
  assert.strictEqual(page.parseFragment('#key=ab&id=x'), null);
  assert.strictEqual(page.parseFragment('#code=%E0%A4%A&key=ab&id=x'), null);
});

test('the device name comes from the user agent', () => {
  const iphone = 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1';
  const ipad = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15';
  const chromeAndroid = 'Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/129.0 Mobile Safari/537.36';
  const edge = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/129.0 Safari/537.36 Edg/129.0';
  assert.strictEqual(page.deviceName(iphone, 5), 'Safari on iPhone');
  assert.strictEqual(page.deviceName(ipad, 5), 'Safari on iPad');
  assert.strictEqual(page.deviceName(ipad, 0), 'Safari on Mac');
  assert.strictEqual(page.deviceName(chromeAndroid, 5), 'Chrome on Android');
  assert.strictEqual(page.deviceName(edge, 0), 'Edge on Windows');
  assert.strictEqual(page.deviceName('curl/8', 0), 'Browser');
});

test('a 401 is told apart by what /info says', () => {
  const stored = { server_id: 'a', spki_sha256: 'k' };
  assert.strictEqual(page.inferUnauthorized(null, null), 'unpaired');
  assert.strictEqual(page.inferUnauthorized(stored, null), 'unreachable');
  assert.strictEqual(page.inferUnauthorized(stored, { server_id: 'A', spki_sha256: 'K' }), 'removed');
  assert.strictEqual(page.inferUnauthorized(stored, { server_id: 'a', spki_sha256: 'other' }), 'changed');
  assert.strictEqual(page.inferUnauthorized(stored, { server_id: 'b', spki_sha256: 'k' }), 'changed');
});

test('a reply older than the one held is dropped', () => {
  const held = { epoch: 'e', revision: 5 };
  assert.ok(page.isCurrent(null, held));
  assert.ok(page.isCurrent(held, { epoch: 'e', revision: 5 }));
  assert.ok(page.isCurrent(held, { epoch: 'e', revision: 6 }));
  assert.ok(!page.isCurrent(held, { epoch: 'e', revision: 4 }));
  assert.ok(page.isCurrent(held, { epoch: 'restarted', revision: 1 }));
});

const projects = [{ id: 'p1', name: 'beta' }, { id: 'p2', name: 'alpha' }, { id: 'p3', name: 'empty' }];
const s = (id, fields) => ({ id, name: id, kind: 'claude', liveness: 'running', card: 'idle', waiting: false, ...fields });
const fixture = () => ({
  p1: [
    s('a', { last_activity_ms: 100 }),
    s('Build', { kind: 'shell', waiting: true, last_activity_ms: 50 }),
    s('gone', { liveness: { exited: { code: 0 } }, card: 'exited (0)', last_seen_ms: 900 }),
  ],
  p2: [
    s('c', { card: 'starting', last_activity_ms: 300 }),
    s('lost', { liveness: 'missing', card: 'not running', waiting: true, last_seen_ms: 10 }),
  ],
});
const view = (fields) => ({ ...page.readView(null), ...fields });
const ids = (result) => result.rows.map((r) => r.session.id);

test('the default list is every live session, waiting first, then the most recent', () => {
  const result = page.arrangeSessions(projects, fixture(), page.readView(null), '');
  assert.deepStrictEqual(ids(result), ['Build', 'c', 'a']);
  assert.deepStrictEqual(result.rows.map((r) => r.project.id), ['p1', 'p2', 'p1']);
  assert.strictEqual(result.shown, 3);
  assert.strictEqual(result.total, 5);
  assert.strictEqual(result.hiddenWaiting, 1, 'the missing waiting session is hidden');
  assert.ok(page.isLive(s('x')));
  assert.ok(!page.isLive(s('x', { liveness: 'missing' })));
  assert.ok(!page.isLive(s('x', { liveness: { exited: { code: null } } })));
});

test('the state, kind and project choices narrow the list', () => {
  const by = (fields, search) => ids(page.arrangeSessions(projects, fixture(), view(fields), search));
  assert.deepStrictEqual(by({ state: 'waiting' }), ['Build', 'lost']);
  assert.deepStrictEqual(by({ state: 'ended' }), ['lost', 'gone']);
  assert.strictEqual(by({ state: 'all' }).length, 5);
  assert.deepStrictEqual(by({ state: 'all', kind: 'shell' }), ['Build']);
  assert.deepStrictEqual(by({ state: 'all', projects: ['p2'] }), ['lost', 'c']);
  assert.strictEqual(by({ state: 'all', projects: ['stale'] }).length, 5, 'a stale project means all');
  assert.deepStrictEqual(by({ state: 'all', projects: ['stale', 'p2'] }), ['lost', 'c']);
  assert.strictEqual(by({ state: 'all', projects: [] }).length, 5);
});

test('the search matches names, trimmed and in any case', () => {
  const by = (search) => ids(page.arrangeSessions(projects, fixture(), view({ state: 'all' }), search));
  assert.deepStrictEqual(by('  bUiL '), ['Build']);
  assert.deepStrictEqual(by('o'), ['lost', 'gone']);
  assert.deepStrictEqual(by('shell'), [], 'the kind is not searched');
  assert.strictEqual(by('   ').length, 5);
});

test('each sort orders the rows, the host order breaking ties', () => {
  const by = (sort) => ids(page.arrangeSessions(projects, fixture(), view({ state: 'all', sort }), ''));
  assert.deepStrictEqual(by('waiting'), ['Build', 'lost', 'gone', 'c', 'a']);
  assert.deepStrictEqual(by('recent'), ['gone', 'c', 'a', 'Build', 'lost'], 'an ended session sorts by when it was last seen');
  assert.deepStrictEqual(by('project'), ['c', 'lost', 'gone', 'a', 'Build']);
  assert.deepStrictEqual(by('name'), ['a', 'Build', 'c', 'gone', 'lost']);
  const twins = { p1: [s('x', { name: 'same' }), s('y', { name: 'same' }), s('z', { name: 'same' })] };
  for (const sort of ['waiting', 'recent', 'project', 'name']) {
    assert.deepStrictEqual(ids(page.arrangeSessions(projects, twins, view({ sort }), '')), ['x', 'y', 'z']);
  }
  assert.strictEqual(page.recencyMs({ last_activity_ms: 5, last_seen_ms: 9, last_stop_at_ms: 7 }), 9);
  assert.strictEqual(page.recencyMs({ last_activity_ms: null, last_seen_ms: undefined, last_stop_at_ms: 3 }), 3);
  assert.strictEqual(page.recencyMs({}), 0);
  assert.strictEqual(page.recencyMs({ last_activity_ms: 50, last_seen_ms: 90, last_stop_at_ms: 70, listed_ms: 20 }), 20,
    'a standing agent held at its last reply sorts by it');
});

test('the silent line counts the run and says when the last came', () => {
  assert.strictEqual(page.silentLine({ count: 4 }), 'no update ×4');
  assert.strictEqual(page.silentLine({ count: 1, last_ms: null }), 'no update ×1');
  const at = new Date(2026, 10, 30, 7, 5).getTime();
  assert.strictEqual(page.silentLine({ count: 4, last_ms: at }), 'no update ×4, last 07:05');
});

test('a waiting session hidden by any choice is counted', () => {
  const hidden = (fields, search) => page.arrangeSessions(projects, fixture(), view(fields), search).hiddenWaiting;
  assert.strictEqual(hidden({ state: 'all' }, ''), 0);
  assert.strictEqual(hidden({ state: 'ended' }, ''), 1, 'by state');
  assert.strictEqual(hidden({ state: 'all', kind: 'claude' }, ''), 1, 'by kind');
  assert.strictEqual(hidden({ state: 'all', projects: ['p2'] }, ''), 1, 'by project');
  assert.strictEqual(hidden({ state: 'all' }, 'gone'), 2, 'by search');
});

test('a stored view is read back, anything odd as the defaults', () => {
  const defaults = { state: 'live', kind: 'all', projects: [], sort: 'waiting' };
  assert.deepStrictEqual(page.readView(null), defaults);
  assert.deepStrictEqual(page.readView('live'), defaults);
  assert.deepStrictEqual(page.readView([1]), defaults);
  assert.deepStrictEqual(page.readView({ state: 'bogus', kind: 3, projects: 'p1', sort: null }), defaults);
  assert.deepStrictEqual(page.readView({ projects: ['p1', 7] }).projects, ['p1']);
  const kept = { state: 'ended', kind: 'codex', projects: ['p1'], sort: 'name' };
  assert.deepStrictEqual(page.readView(JSON.parse(JSON.stringify(kept))), kept);
  assert.deepStrictEqual({ ...page.DEFAULT_VIEW, projects: [...page.DEFAULT_VIEW.projects] }, defaults);
});

test('an empty list says why', () => {
  const none = page.arrangeSessions(projects, {}, page.readView(null), '');
  assert.strictEqual(page.emptyText(none, page.readView(null), ''), 'No sessions.');
  const cold = { p1: [s('a', { liveness: 'missing' }), s('b', { liveness: 'missing' })] };
  const result = page.arrangeSessions(projects, cold, page.readView(null), '');
  assert.strictEqual(result.shown, 0);
  assert.strictEqual(page.emptyText(result, page.readView(null), ''), 'No live sessions; 2 not running.');
  assert.strictEqual(page.emptyText(result, view({ kind: 'shell' }), ''), 'Nothing matches these filters.');
  assert.strictEqual(page.emptyText(result, page.readView(null), 'zz'), 'Nothing matches these filters.');
});

test('the filters button counts the choices that differ from the defaults', () => {
  assert.strictEqual(page.changedCount(page.readView(null), projects), 0);
  assert.strictEqual(page.changedCount(view({ state: 'all', sort: 'name' }), projects), 2);
  assert.strictEqual(page.changedCount(view({ kind: 'shell', projects: ['p1', 'p2'] }), projects), 2);
  assert.strictEqual(page.changedCount(view({ projects: ['gone'] }), projects), 0);
});

test('times read as a person says them', () => {
  const now = 10 * 86400 * 1000;
  assert.strictEqual(page.sinceText(null, now), '');
  assert.strictEqual(page.sinceText(now - 5000, now), 'just now');
  assert.strictEqual(page.sinceText(now - 5 * 60000, now), '5 min ago');
  assert.strictEqual(page.sinceText(now - 3 * 3600000, now), '3 h ago');
  assert.strictEqual(page.sinceText(now - 2 * 86400000, now), '2 d ago');
});

test('a route fills its id', () => {
  assert.deepStrictEqual(page.route(page.API.send, 'x y'), { method: 'POST', path: '/api/v1/sessions/x%20y/send' });
  assert.deepStrictEqual(page.route(page.API.info), { method: 'GET', path: '/api/v1/info' });
});

test('a conversation query asks for the last turns or those before one', () => {
  assert.strictEqual(page.conversationQuery(null), '?from=last&limit=20');
  assert.strictEqual(page.conversationQuery(7), '?before=7&limit=20');
});

test('turns merge by number', () => {
  const turn = (n, text) => ({ n, final_text: text || `answer ${n}` });
  const held = [turn(3), turn(4)];
  const ns = (turns) => turns.map((t) => t.n);

  const replaced = page.mergeTurns(held, { total: 5, turns: [turn(4, 'new'), turn(5)] });
  assert.deepStrictEqual(ns(replaced), [3, 4, 5]);
  assert.strictEqual(replaced[1].final_text, 'new');

  const gap = page.mergeTurns(held, { total: 9, turns: [turn(8), turn(9)] });
  assert.deepStrictEqual(ns(gap), [8, 9], 'a gap drops the held turns');

  const earlier = page.mergeTurns(held, { total: 4, turns: [turn(1), turn(2)] });
  assert.deepStrictEqual(ns(earlier), [1, 2, 3, 4]);

  const same = { total: 4, turns: [turn(3), turn(4)] };
  assert.deepStrictEqual(page.mergeTurns(page.mergeTurns(held, same), same), page.mergeTurns(held, same));

  assert.deepStrictEqual(ns(page.mergeTurns(held, { total: 3, turns: [] })), [3], 'past the total is gone');
  assert.deepStrictEqual(ns(page.mergeTurns([], { total: 2, turns: [turn(1), turn(2)] })), [1, 2]);

  const range = (from, to) => Array.from({ length: to - from + 1 }, (_, i) => turn(from + i));
  const lowGap = page.mergeTurns(range(51, 70), { total: 70, turns: range(1, 20) });
  assert.deepStrictEqual(ns(lowGap), ns(range(1, 20)), 'a gap on the low side drops the held turns');
  const adjacent = page.mergeTurns(range(21, 40), { total: 40, turns: range(1, 20) });
  assert.deepStrictEqual(ns(adjacent), ns(range(1, 40)));
  const oneBelow = page.mergeTurns(range(22, 40), { total: 40, turns: range(1, 21) });
  assert.deepStrictEqual(ns(oneBelow), ns(range(1, 40)), 'a page ending one below the first held turn merges');
});

test('an entry is marked by everything but its quiet seconds', () => {
  const entry = { id: 'a', name: 'one', card: 'working', last_stop_at_ms: 5, last_seen_ms: 10, quiet_secs: 1 };
  assert.strictEqual(page.entryMark(entry).key, page.entryMark({ ...entry, quiet_secs: 99 }).key);
  assert.notStrictEqual(page.entryMark(entry).key, page.entryMark({ ...entry, last_seen_ms: 11 }).key);
  // The list cuts long notes and says so; the session read alone does not.
  const cut = { ...entry, notes: 'a lon', truncated: ['notes'] };
  assert.strictEqual(page.entryMark(cut).key, page.entryMark({ ...entry, notes: 'a long note' }).key);
  assert.strictEqual(page.entryMark(entry).card, 'working');
  assert.strictEqual(page.entryMark(entry).stop, 5);
});

test('a turn boundary is a change of card or last stop', () => {
  const entry = { id: 'a', name: 'one', card: 'working', last_stop_at_ms: 5, last_seen_ms: 10, last_activity_ms: 10 };
  const mark = page.entryMark(entry);
  assert.ok(page.turnBoundary(mark, page.entryMark({ ...entry, card: 'review' })));
  assert.ok(page.turnBoundary(mark, page.entryMark({ ...entry, last_stop_at_ms: 6 })));
  assert.ok(!page.turnBoundary(mark, page.entryMark({ ...entry, name: 'renamed' })), 'a rename');
  assert.ok(!page.turnBoundary(mark, page.entryMark({ ...entry, last_activity_ms: 11 })), 'a print');
  assert.ok(!page.turnBoundary(mark, page.entryMark({ ...entry, last_seen_ms: 11 })), 'a hook');
  assert.ok(!page.turnBoundary(null, mark), 'no previous entry');
});

test('earlier turns are asked for before the lowest held', () => {
  assert.strictEqual(page.earlierBefore([]), null);
  assert.strictEqual(page.earlierBefore([{ n: 1 }, { n: 2 }]), null);
  assert.strictEqual(page.earlierBefore([{ n: 21 }, { n: 22 }]), 21);
});

test('the reply box keeps what was typed after a send', () => {
  assert.strictEqual(page.afterSend('second', 'second'), '');
  assert.strictEqual(page.afterSend('second extra', 'second'), ' extra');
  assert.strictEqual(page.afterSend('  second extra', 'second'), ' extra');
  assert.strictEqual(page.afterSend('second\n', 'second'), '');
  assert.strictEqual(page.afterSend('seco extra', 'second'), 'seco extra', 'an edited box is kept whole');
  assert.strictEqual(page.afterSend('', 'second'), '');
  assert.strictEqual(page.afterSend('secondary', 'second'), 'ary', 'the rule is a prefix rule');
});

test('a route fills its session and its run', () => {
  assert.deepStrictEqual(
    page.route(page.API.runOutput, 'a b', 3),
    { method: 'GET', path: '/api/v1/sessions/a%20b/runs/3/output' },
  );
  assert.deepStrictEqual(page.route(page.API.runs, 'x'), { method: 'GET', path: '/api/v1/sessions/x/runs' });
  assert.deepStrictEqual(page.route(page.API.screen, 'x', 3), { method: 'GET', path: '/api/v1/sessions/x/screen' });
});

test('commands and services keep runs', () => {
  const kinds = ['claude', 'codex', 'shell', 'command', 'service'];
  assert.deepStrictEqual(kinds.filter((kind) => page.hasRuns({ kind })), ['command', 'service']);
});

test('the run shown is the one chosen while it is kept, else the newest', () => {
  const runs = [{ n: 4 }, { n: 6 }, { n: 5 }];
  assert.strictEqual(page.defaultRun(runs).n, 6, 'out of order');
  assert.strictEqual(page.defaultRun(runs, null).n, 6);
  assert.strictEqual(page.defaultRun(runs, 4).n, 4, 'an explicit choice');
  assert.strictEqual(page.defaultRun(runs, 1).n, 6, 'a choice the host no longer keeps');
  assert.strictEqual(page.defaultRun([]), null);
  assert.strictEqual(page.defaultRun(undefined, 2), null);
});

test('durations read as the Mac says them', () => {
  assert.strictEqual(page.durationText(1234), '1.2 s');
  assert.strictEqual(page.durationText(45000), '45 s');
  assert.strictEqual(page.durationText(182000), '3 min 2 s');
  assert.strictEqual(page.durationText(64 * 60000), '1 h 4 min');
  assert.strictEqual(page.durationText(-5), '0.0 s', 'a clock behind the host');
});

test('a run row says when, how long and how it ended', () => {
  const now = 10 * 60000;
  const run = (fields) => ({ n: 3, started_ms: now - 5 * 60000, artifacts: [], ...fields });
  const open = page.runRow(run({ ended_ms: null, exit: null }), now);
  assert.deepStrictEqual([open.label, open.meta], ['Run 3', '5 min ago · 5 min 0 s · running']);
  const ok = page.runRow(run({ ended_ms: now - 5 * 60000 + 1200, exit: 0, artifacts: ['report.txt'] }), now);
  assert.deepStrictEqual([ok.meta, ok.artifacts], ['5 min ago · 1.2 s · ok', ['report.txt']]);
  assert.strictEqual(page.runRow(run({ ended_ms: now, exit: 2 }), now).meta.split(' · ').pop(), 'exit 2');
  assert.strictEqual(page.runRow(run({ ended_ms: now, exit: null }), now).meta.split(' · ').pop(), 'killed', 'closed with no code');
  assert.deepStrictEqual(page.runRow({ n: 1, started_ms: now, ended_ms: now, exit: 0 }, now).artifacts, []);
});

test('a run is read until it has been read since it closed', () => {
  const closed = { n: 2, ended_ms: 50 };
  assert.ok(page.needsOutput(null, closed), 'nothing read');
  assert.ok(page.needsOutput({ n: 1, ended_ms: 50 }, closed), 'another run read');
  assert.ok(page.needsOutput({ n: 2, ended_ms: null }, { n: 2, ended_ms: null }), 'open: every tick');
  assert.ok(page.needsOutput({ n: 2, ended_ms: null }, closed), 'closed since the read');
  assert.ok(!page.needsOutput({ n: 2, ended_ms: 50 }, closed), 'finished and read');
});

test('the pins list the files of listed projects, as the Mac places them', () => {
  const spaces = [{ id: 's1', name: 'Work' }, { id: 'g', name: 'Everywhere', view: true }];
  const file = (project, path, x, y) => ({ target: { file: { project, path } }, rect: { x, y, w: 2, h: 2 } });
  const session = { target: { session: { session: 'r1' } }, rect: { x: 0, y: 0, w: 2, h: 2 } };
  const setsBySpace = {
    s1: [
      { id: 'a', name: 'Desk', items: [file('p1', 'low.md', 0, 4), session, file('p1', 'right.md', 3, 0), file('p1', 'left.md', 0, 0), file('p1', 'tie.md', 0, 4), file('worker', 'hidden.md', 0, 1)] },
      { id: 'b', name: 'Sessions', items: [session] },
      { id: 'c', name: 'Recent', rule: { recent: { hours: 24 } }, items: [file('p1', 'ruled.md', 0, 0)] },
    ],
    g: [{ id: 'd', name: 'Global', items: [file('p2', 'global.md', 0, 0)] }],
  };
  const groups = page.pinGroups(spaces, setsBySpace, projects);
  assert.deepStrictEqual(groups.map((g) => [g.set.id, g.space.name]), [['a', 'Work'], ['d', 'Everywhere']]);
  assert.deepStrictEqual(groups[0].rows.map((r) => r.path), ['left.md', 'right.md', 'low.md', 'tie.md'], 'by y, then x, ties in stored order');
  assert.deepStrictEqual(groups[1].rows, [{ path: 'global.md', project: { id: 'p2', name: 'alpha' } }]);
  assert.deepStrictEqual(page.pinGroups(spaces, {}, projects), [], 'a space whose sets failed');
});

test('a ticket route fills its ticket and nothing else does', () => {
  assert.deepStrictEqual(page.route(page.API.ticket, 't 1'), { method: 'GET', path: '/api/v1/dispatch/tickets/t%201' });
  assert.deepStrictEqual(page.route(page.API.tickets), { method: 'GET', path: '/api/v1/dispatch/tickets' });
  assert.deepStrictEqual(page.route(page.API.sessions, 'p'), { method: 'GET', path: '/api/v1/projects/p/sessions' });
});

test('only a frame about the tickets is tickets only', () => {
  assert.ok(page.ticketsOnly({ type: 'changed', resource: { kind: 'tickets', id: '' }, revision: 4 }));
  assert.ok(!page.ticketsOnly({ type: 'changed', resource: { kind: 'session', id: 'x' }, revision: 4 }));
  assert.ok(!page.ticketsOnly({ type: 'resync_required' }));
  assert.ok(!page.ticketsOnly(null));
});

test('a hint brings the next poll forward, no sooner than 3 s after the last began', () => {
  assert.strictEqual(page.nextDelay(1000, 0, false, 20000), 20000, 'no hint: the cadence');
  assert.strictEqual(page.nextDelay(1000, 0, true, 20000), 2000, 'inside the window: the rest of it');
  assert.strictEqual(page.nextDelay(5000, 0, true, 20000), 0, 'past the window: at once');
  assert.strictEqual(page.nextDelay(5000, null, true, 3000), 0, 'never polled');
});

test('the tickets are stale when the mark moved or another ticket is open', () => {
  const held = { epoch: 'e', revision: 5, ticket: null };
  const mark = { epoch: 'e', revision: 5 };
  assert.ok(page.ticketsStale(null, mark, null), 'nothing held');
  assert.ok(!page.ticketsStale(held, mark, null));
  assert.ok(!page.ticketsStale(held, mark, undefined));
  assert.ok(page.ticketsStale(held, { epoch: 'e', revision: 6 }, null), 'another revision');
  assert.ok(page.ticketsStale(held, { epoch: 'f', revision: 5 }, null), 'another epoch');
  assert.ok(page.ticketsStale(held, mark, 't1'), 'a ticket opened');
  assert.ok(!page.ticketsStale({ ...held, ticket: 't1' }, mark, 't1'));
  assert.ok(page.ticketsStale({ ...held, ticket: 't1' }, mark, 't2'), 'another ticket');
});

test('open tickets group by project in host order; closed ones apart, newest first', () => {
  const t = (id, project, state, updated) => ({ id, project, state, updated_ms: updated });
  const result = page.ticketGroups({
    tickets: [
      t('a', 'Zed', 'active', 1),
      t('b', 'Alpha', 'parked', 2),
      t('c', 'Zed', 'closed', 3),
      t('d', 'Zed', 'queued', 4),
      t('e', 'Alpha', 'closed', 9),
    ],
  });
  assert.deepStrictEqual(result.groups.map((g) => [g.project, g.tickets.map((x) => x.id)]), [['Zed', ['a', 'd']], ['Alpha', ['b']]]);
  assert.deepStrictEqual(result.closed.map((x) => x.id), ['e', 'c']);
  assert.deepStrictEqual(page.ticketGroups(null), { groups: [], closed: [] });
});

test('pending decisions are those not settled', () => {
  const d = (id, state) => ({ id, state });
  const detail = { decisions: [d('a', 'pending'), d('b', 'answered'), d('c', 'acted'), d('e', 'cancelled'), d('f', 'cancelling'), d('g', 'new-word')] };
  assert.deepStrictEqual(page.pendingDecisions(detail).map((x) => x.id), ['a', 'f', 'g']);
  assert.deepStrictEqual(page.pendingDecisions({}), []);
});

test('a decision shows the files of its stage, or the nearest earlier stage with some', () => {
  const file = (stage, n, name) => ({ stage, n, name, key: `${stage}-${n}-${name}` });
  const attempt = (stage, n, context, names) => ({ stage, n, context, files: names.map((x) => file(stage, n, x)) });
  const stages = ['investigate', 'plan', 'implement', 'review'];
  const attempts = [
    attempt('investigate', 1, 'root', ['notes']),
    attempt('implement', 1, 'frontend', ['old']),
    attempt('implement', 2, 'backend', ['b2']),
    attempt('implement', 3, 'frontend', ['f3']),
    attempt('implement', 4, 'frontend', []),
    attempt('review', 1, 'root', []),
  ];
  const names = (files) => files.map((f) => `${f.stage} ${f.n} ${f.name}`);
  assert.deepStrictEqual(names(page.decisionFiles(attempts, stages, 'implement')), ['implement 3 f3', 'implement 2 b2'], 'per lane, the newest attempt with files');
  assert.deepStrictEqual(names(page.decisionFiles(attempts, stages, 'review')), ['implement 3 f3', 'implement 2 b2'], 'a gate with none: the stage before');
  assert.deepStrictEqual(names(page.decisionFiles(attempts, stages, 'plan')), ['investigate 1 notes'], 'a stage with no attempt: the one before');
  assert.deepStrictEqual(names(page.decisionFiles(attempts, stages, 'merge')), [], 'not among the stages: only itself');
  assert.deepStrictEqual(names(page.decisionFiles([attempt('merge', 1, 'root', ['m'])], stages, 'merge')), ['merge 1 m']);
  assert.deepStrictEqual(page.decisionFiles([], stages, 'review'), [], 'no file anywhere');
  assert.deepStrictEqual(page.decisionFiles(undefined, undefined, 'plan'), []);
});

test('the tickets notice says when no runner answers or there are none', () => {
  const one = [{ id: 't1' }];
  assert.strictEqual(page.ticketsNotice({ connected: false, tickets: one }), 'Dispatch is not running on the host. These are the tickets as last seen.');
  assert.strictEqual(page.ticketsNotice({ connected: false, tickets: [] }), 'Dispatch is not running on the host, and Switchboard has seen no tickets since it started.');
  assert.strictEqual(page.ticketsNotice({ connected: true, tickets: [] }), 'No tickets.');
  assert.strictEqual(page.ticketsNotice({ connected: true, tickets: one }), '');
});

// --- Markdown answers

/** A stand-in for `document` that records every node it makes. */
function standIn() {
  const made = [];
  class El {
    constructor(tag) {
      this.tag = tag;
      this.children = [];
      this.className = '';
    }

    append(...kids) {
      for (const kid of kids) this.children.push(kid);
    }

    set textContent(text) {
      this.children = text === '' ? [] : [{ text: String(text) }];
    }

    get textContent() {
      return this.children.map((c) => (c instanceof El ? c.textContent : c.text)).join('');
    }
  }
  const doc = {
    made,
    createElement(tag) {
      const el = new El(tag);
      made.push(el);
      return el;
    },
    createTextNode(text) {
      const node = { text };
      made.push(node);
      return node;
    },
  };
  return { doc, holder: new El('div'), El };
}

/** What `text` draws, as `[tag, {attrs}?, ...kids]` with text as strings. */
function md(text) {
  const { doc, holder } = standIn();
  page.renderAnswer(doc, holder, text);
  assert.strictEqual(holder.className, 'answer', `drawn as Markdown: ${text}`);
  const shape = (n) => {
    if (n.text !== undefined) return n.text;
    const attrs = {};
    for (const k of ['className', 'href', 'target', 'rel', 'start']) if (n[k]) attrs[k] = n[k];
    const kids = n.children.map(shape);
    return Object.keys(attrs).length ? [n.tag, attrs, ...kids] : [n.tag, ...kids];
  };
  return holder.children.map(shape);
}

function tags(text) {
  const { doc, holder } = standIn();
  page.renderAnswer(doc, holder, text);
  return new Set(doc.made.filter((n) => n.tag).map((n) => n.tag));
}

test('paragraphs and headings', () => {
  assert.deepStrictEqual(md('one\ntwo\n\nthree'), [['p', 'one\ntwo'], ['p', 'three']]);
  assert.deepStrictEqual(md('# One\n## Two ##\n###### Six\n####### seven\n#tag'), [
    ['h1', 'One'], ['h2', 'Two'], ['h6', 'Six'], ['p', '####### seven\n#tag'],
  ]);
});

test('nested bullet and ordered lists keep an ordered start', () => {
  assert.deepStrictEqual(md('- a\n  - b\n    - c\n- d'), [
    ['ul',
      ['li', ['p', 'a'], ['ul', ['li', ['p', 'b'], ['ul', ['li', ['p', 'c']]]]]],
      ['li', ['p', 'd']]],
  ]);
  assert.deepStrictEqual(md('3. x\n4. y\n\n1) z'), [
    ['ol', { start: 3 }, ['li', ['p', 'x']], ['li', ['p', 'y']]],
    ['ol', ['li', ['p', 'z']]],
  ]);
  // Continuation by the marker's own width plus its spaces.
  assert.deepStrictEqual(md('10.  ten\n     more'), [['ol', { start: 10 }, ['li', ['p', 'ten\nmore']]]]);
  assert.deepStrictEqual(md('Steps:\n- one\n- two'), [['p', 'Steps:'], ['ul', ['li', ['p', 'one']], ['li', ['p', 'two']]]]);
});

test('emphasis, strong and both, by the flanking rules', () => {
  assert.deepStrictEqual(md('*a* _b_ **c** __d__ ***e***'), [['p',
    ['em', 'a'], ' ', ['em', 'b'], ' ', ['strong', 'c'], ' ', ['strong', 'd'], ' ', ['em', ['strong', 'e']]]]);
  assert.deepStrictEqual(md('**bold *and em* too**'), [['p', ['strong', 'bold ', ['em', 'and em'], ' too']]]);
  assert.deepStrictEqual(md('snake_case_name and 2 * 3 * 4'), [['p', 'snake_case_name and 2 * 3 * 4']]);
  assert.deepStrictEqual(md('****four**** *open'), [['p', '****four**** *open']]);
});

test('inline code, fenced code, indented code and quotes', () => {
  assert.deepStrictEqual(md('a `b *c*` d `` e`f `` g'), [['p', 'a ', ['code', 'b *c*'], ' d ', ['code', 'e`f'], ' g']]);
  assert.deepStrictEqual(md('```rust\nfn main() {}\n  x\n```\nafter'), [['pre', ['code', 'fn main() {}\n  x']], ['p', 'after']]);
  assert.deepStrictEqual(md('~~~\n```\n~~~'), [['pre', ['code', '```']]]);
  assert.deepStrictEqual(md('    indented\n    code\n\npara'), [['pre', ['code', 'indented\ncode']], ['p', 'para']]);
  assert.deepStrictEqual(md('> a\n> > b\n\nc'), [['blockquote', ['p', 'a'], ['blockquote', ['p', 'b']]], ['p', 'c']]);
  assert.deepStrictEqual(md('---\n* * *'), [['hr'], ['hr']]);
});

test('tabs indent blocks, and code keeps its own', () => {
  assert.deepStrictEqual(md('```make\nall:\n\tcc x.c\n```'), [['pre', ['code', 'all:\n\tcc x.c']]]);
  assert.deepStrictEqual(md('\tif x {\n\t\ty()\n\t}'), [['pre', ['code', 'if x {\n\ty()\n}']]]);
  assert.deepStrictEqual(md('- a\n\n  ```\n  \tb\n  ```'), [['ul', ['li', ['p', 'a'], ['pre', ['code', '\tb']]]]]);
  // A tab cut through by a list item's indent leaves the columns past it.
  assert.deepStrictEqual(md('- a\n\t- b'), [['ul', ['li', ['p', 'a'], ['ul', ['li', ['p', 'b']]]]]]);
  // A tab after a marker spans only to the next stop from where it is.
  for (const quote of ['>\tfoo', '> \tfoo']) {
    assert.deepStrictEqual(md(quote), [['blockquote', ['p', 'foo']]], quote);
  }
  assert.deepStrictEqual(md('>\t- item'), [['blockquote', ['ul', ['li', ['p', 'item']]]]]);
  assert.deepStrictEqual(md('>\t\tfoo'), [['blockquote', ['pre', ['code', '  foo']]]]);
  for (const bullet of ['-\tfoo', '- \tfoo']) {
    assert.deepStrictEqual(md(bullet), [['ul', ['li', ['p', 'foo']]]], bullet);
  }
  assert.deepStrictEqual(md('1. \tfoo'), [['ol', ['li', ['p', 'foo']]]]);
});

test('links: http and https only, opened apart from the page', () => {
  const link = (href, text) => ['a', { href, target: '_blank', rel: 'noopener noreferrer' }, text];
  assert.deepStrictEqual(md('[a](https://example.com/x) [b](http://h/p(1) "t") <https://example.com>'), [['p',
    link('https://example.com/x', 'a'), ' ', link('http://h/p(1)', 'b'), ' ', link('https://example.com/', 'https://example.com')]]);
  for (const bad of [
    '[x](javascript:alert(1))',
    '[x](JavaScript:alert(1))',
    '[x]( \tjava\tscript:alert(1))',
    '[x](data:text/html,hi)',
    '[x](//host/path)',
    '[x](src/app.rs:12)',
    '[x](javascript&#58;alert(1))',
    '[x](<javascript:alert(1)>)',
    '<javascript:alert(1)>',
  ]) {
    assert.deepStrictEqual(md(bad), [['p', bad]], bad);
    assert.ok(!tags(bad).has('a'), bad);
  }
  assert.strictEqual(page.safeHref('  JaVaScRiPt:alert(1)'), null);
  assert.strictEqual(page.safeHref('https://h/<X>'), null);
  assert.strictEqual(page.safeHref('http:foo'), 'http://foo/');
  assert.deepStrictEqual(md('src/app.rs:12 and [a] b ]'), [['p', 'src/app.rs:12 and [a] b ]']]);
  // Links never nest; the outer brackets stay text.
  assert.deepStrictEqual(md('[a [b](https://x/) c](https://y/)'), [['p', '[a ', link('https://x/', 'b'), ' c](https://y/)']]);
  assert.deepStrictEqual(md('[see <https://x/>](https://y/)'), [['p', '[see ', link('https://x/', 'https://x/'), '](https://y/)']]);
  for (const image of ['![see <https://x/>](https://y/)', '![a [b](https://x/)](https://y/)']) {
    assert.deepStrictEqual(md(image), [['p', image]], image);
  }
});

test('an image shows its source', () => {
  assert.deepStrictEqual(md('see ![a *b*](https://x/i.png) here'), [['p', 'see ![a *b*](https://x/i.png) here']]);
  assert.ok(!tags('![a](https://x/i.png)').has('img'));
});

test('raw HTML is text, and only the allowed elements are made', () => {
  const text = '<script>window.x=1</script>\n\n<img src=x onerror="window.x=1">\n\n<b>bold</b> <a href="javascript:1">a</a>';
  assert.deepStrictEqual(md(text), [
    ['p', '<script>window.x=1</script>'],
    ['p', '<img src=x onerror="window.x=1">'],
    ['p', '<b>bold</b> <a href="javascript:1">a</a>'],
  ]);
  const allowed = new Set(['p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'pre', 'code', 'blockquote', 'ul', 'ol', 'li', 'hr',
    'em', 'strong', 'a', 'div', 'table', 'thead', 'tbody', 'tr', 'th', 'td']);
  const every = '# h\n> q\n- l\n1. o\n\n```\nc\n```\n\n| a |\n|---|\n| b |\n\n***\n*e* **s** `c` [l](https://x/)';
  for (const tag of tags(every)) assert.ok(allowed.has(tag), tag);
  assert.strictEqual(tags(every).size, 19);
});

test('a masked secret shows as written', () => {
  assert.deepStrictEqual(md('<API_TOKEN> and <__X__> and <A_B> <C_D>'), [['p', '<API_TOKEN> and <__X__> and <A_B> <C_D>']]);
  const inLink = '[x](https://h/?k=<SECRET_KEY>)';
  assert.deepStrictEqual(md(inLink), [['p', inLink]]);
  assert.deepStrictEqual(md('<https://h/?k=<SECRET_KEY>>'), [['p', '<https://h/?k=<SECRET_KEY>>']]);
});

test('tables: alignment, escaped pipes, short rows left short, extra cells dropped', () => {
  assert.deepStrictEqual(md('| a | b | c |\n|:--|:-:|--:|\n| 1 | `x\\|y` | 3 | 4 |\n| only |\n\nafter'), [
    ['div', { className: 'table-scroll' }, ['table',
      ['thead', ['tr',
        ['th', 'a'], ['th', { className: 'align-center' }, 'b'], ['th', { className: 'align-right' }, 'c']]],
      ['tbody',
        ['tr', ['td', '1'], ['td', { className: 'align-center' }, ['code', 'x|y']], ['td', { className: 'align-right' }, '3']],
        ['tr', ['td', 'only']]]]],
    ['p', 'after'],
  ]);
  // A header and delimiter of different widths are not a table.
  assert.deepStrictEqual(md('| a | b |\n|---|'), [['p', '| a | b |\n|---|']]);
});

test('an unclosed fence runs to the end; a cut text may start inside one', () => {
  assert.deepStrictEqual(md('text\n```\ncode\n\nmore'), [['p', 'text'], ['pre', ['code', 'code\n\nmore']]]);
  assert.deepStrictEqual(md('- ```\n  in item\nout'), [['ul', ['li', ['pre', ['code', 'in item']]]], ['p', 'out']]);
  // The host cut the front off a fenced block: its closer now opens one.
  assert.deepStrictEqual(md('let x = 1;\n```\nafter'), [['p', 'let x = 1;'], ['pre', ['code', 'after']]]);
  const long = 'x'.repeat(100000);
  assert.deepStrictEqual(md(`\`\`\`\n${long}\n\`\`\``), [['pre', ['code', long]]]);
});

test('a reader that throws leaves the whole text as plain text', () => {
  const { doc, holder } = standIn();
  page.renderAnswer(doc, holder, '# not *drawn*', () => { throw new Error('boom'); });
  assert.strictEqual(holder.textContent, '# not *drawn*');
  assert.strictEqual(holder.className, 'answer plain');
  // So does a tree with an element or a link the renderer does not make.
  page.renderAnswer(doc, holder, 'a', () => [{ tag: 'script', kids: ['x'] }]);
  assert.deepStrictEqual([holder.textContent, holder.className], ['a', 'answer plain']);
  page.renderAnswer(doc, holder, 'b', () => [{ tag: 'a', href: 'javascript:x', kids: ['x'] }]);
  assert.deepStrictEqual([holder.textContent, holder.className], ['b', 'answer plain']);
});

test('pathological text is read in bounded time, depth and size', () => {
  const size = 200000;
  const rep = (s) => s.repeat(Math.ceil(size / s.length)).slice(0, size);
  const header = (cols) => `|${'h|'.repeat(cols)}\n|${'-|'.repeat(cols)}\n`;
  const cases = {
    stars: `a${rep('*a')}`,
    underscores: `a ${rep('_a _')}`,
    brackets: rep('['),
    'link openers': rep(']('),
    backticks: Array.from({ length: 40000 }, (_, i) => `${'`'.repeat(1 + (i % 7))}a`).join(''),
    quotes: rep('>'),
    'nested quotes': rep('> ') + 'a',
    'nested lists': `${rep('- ')}a`,
    'list items': rep('-\n'),
    'nested emphasis': rep('*a **b _c ***d '),
    'parentheses in links': rep('[](()'),
    'long addresses': rep('[](a'),
    names: rep('<a_b'),
    entities: rep('&amp;&#x41;&#'),
    'wide header, 65 columns': header(65) + rep('x\n'),
    'wide header, 1000 columns': header(1000) + rep('x\n'),
    'one long line': 'a'.repeat(size),
  };
  for (const [name, text] of Object.entries(cases)) {
    const { doc, holder, El } = standIn();
    const start = Date.now();
    page.renderAnswer(doc, holder, text);
    const ms = Date.now() - start;
    assert.strictEqual(holder.className, 'answer', `${name} drew`);
    assert.ok(ms < 2000, `${name}: ${ms} ms`);
    let deepest = 0;
    const walk = (n, d) => {
      deepest = Math.max(deepest, d);
      if (n instanceof El) for (const kid of n.children) walk(kid, d + 1);
    };
    walk(holder, 0);
    assert.ok(deepest <= 100, `${name}: depth ${deepest}`);
    assert.ok(doc.made.length <= 2 * text.length, `${name}: ${doc.made.length} nodes for ${text.length} characters`);
  }
});

// --- a standing agent's items board

const question = (key, extra = {}) => ({
  key,
  state: 'needs_answer',
  title: `${key}?`,
  options: [{ word: 'merge', consequence: 'it merges', recommended: true }, { word: 'wait' }],
  ...extra,
});

test('a standing agent is told by where it runs', () => {
  assert.strictEqual(page.standingName({ kind: 'claude', cwd: '/Users/x/data/standing/Ops' }), 'ops');
  assert.strictEqual(page.standingName({ kind: 'codex', cwd: '/d/standing/ops/' }), 'ops');
  assert.strictEqual(page.standingName({ kind: 'shell', cwd: '/d/standing/ops' }), null);
  assert.strictEqual(page.standingName({ kind: 'claude', cwd: '/d/standing' }), null);
  assert.strictEqual(page.standingName({ kind: 'claude', cwd: '/d/standings/ops' }), null);
  assert.strictEqual(page.standingName(null), null);
});

test('the board groups open items as the Mac does and counts the closes of today', () => {
  const fired = { ticket: { ticket: 't1', what: 'done', fired: 'ticket t1 is done' } };
  const board = page.itemBoard([
    question('D1'),
    { key: 'D2', state: 'owner_todo', title: 'Rotate' },
    question('D3', { answer: { words: 'merge', by: 'tapped', at_ms: 1 } }),
    { key: 'D4', state: 'waiting', title: 'later', waits_on: { due_ms: 500, next: 'go' } },
    { key: 'D5', state: 'waiting', title: 'no time', waits_on: { event: 'a deploy', next: 'go' } },
    { key: 'D6', state: 'waiting', title: 'overdue', due: true, waits_on: { due_ms: 900, next: 'go' } },
    { key: 'D7', state: 'waiting', title: 'fired', waits_on: { next: 'go', ...fired } },
    { key: 'D8', state: 'waiting', title: 'sooner', waits_on: { due_ms: 100, next: 'go' } },
    { key: 'D9', state: 'done', title: 'old', closed_ms: 10 },
    { key: 'D10', state: 'dropped', title: 'today', closed_ms: 2000 },
  ], 1000);
  const keys = (rows) => rows.map((r) => r.key);
  assert.deepStrictEqual(keys(board.needsYou), ['D1', 'D2']);
  assert.deepStrictEqual(keys(board.answered), ['D3', 'D7']);
  assert.deepStrictEqual(keys(board.waiting), ['D6', 'D5', 'D8', 'D4']);
  assert.strictEqual(board.doneToday, 1);
  assert.strictEqual(board.closedEarlier, true);
});

test('closed items left out of the reply are counted beside the closes of today', () => {
  const today = { key: 'D2', state: 'done', title: 'today', closed_ms: 2000 };
  const earlier = { key: 'D1', state: 'done', title: 'old', closed_ms: 10 };
  const all = page.itemBoard([earlier, today], 1000);
  assert.strictEqual(page.doneLine(all, 0), 'Done today 1');
  assert.strictEqual(page.doneLine(all, 40), 'Done today 1 · 40 closed left out');
  // With no earlier close sent, one left out may be today's.
  const some = page.itemBoard([today, question('D3')], 1000);
  assert.strictEqual(some.closedEarlier, false);
  assert.strictEqual(page.doneLine(some, 0), 'Done today 1');
  assert.strictEqual(page.doneLine(some, 40), 'Done today 1+ · 40 closed left out');
});

test('a to-do answers done, and "other" is offered only where the Mac offers it', () => {
  assert.deepStrictEqual(page.itemWords({ state: 'owner_todo', options: [] }).map((w) => w.word), ['done']);
  assert.deepStrictEqual(page.itemWords(question('D1')).map((w) => w.word), ['merge', 'wait']);
  assert.ok(page.offersOther(question('D1')));
  assert.ok(!page.offersOther({ state: 'owner_todo', options: [] }));
  assert.ok(!page.offersOther(question('D1', { options: [] })));
  assert.ok(!page.offersOther(question('D1', { options: [{ word: 'other' }] })));
  assert.ok(!page.offersOther(question('D1', { answer: { words: 'wait' } })));
});

test('Send carries the staged answers in row order and keeps what still stands', () => {
  const board = page.itemBoard([question('D1'), question('D2'), { key: 'D3', state: 'owner_todo', title: 't' }, question('D4')], 0);
  const staged = new Map([
    ['D3', 'done'],
    ['D2', page.OWN_CHOICE],
    ['D1', 'merge'],
    ['D4', page.OWN_CHOICE],
    ['D9', 'merge'],
  ]);
  const own = new Map([['D2', '  not   yet\n please '], ['D4', '   ']]);
  const { send, staged: kept, own: keptOwn } = page.stagedSend(board, staged, own);
  assert.deepStrictEqual(send, {
    answers: [{ key: 'D1', word: 'merge' }, { key: 'D3', word: 'done' }],
    own: [{ key: 'D2', text: 'not yet please' }],
  });
  // A blank "other" stays chosen and is not counted; a row gone goes.
  assert.deepStrictEqual(Array.from(kept.keys()).sort(), ['D1', 'D2', 'D3', 'D4']);
  assert.deepStrictEqual(Array.from(keptOwn.keys()).sort(), ['D2', 'D4']);

  // An answered row, and a word the item no longer offers, drop.
  const later = page.itemBoard([
    question('D1', { answer: { words: 'merge' } }),
    question('D2'),
    { key: 'D3', state: 'owner_todo', title: 't' },
    question('D4', { options: [{ word: 'ship' }] }),
  ], 0);
  const after = page.stagedSend(later, new Map([['D1', 'merge'], ['D3', 'gone'], ['D2', 'wait'], ['D4', page.OWN_CHOICE]]), new Map());
  assert.deepStrictEqual(send.answers.length + send.own.length, 3);
  assert.deepStrictEqual(after.send.answers, [{ key: 'D2', word: 'wait' }]);
  assert.deepStrictEqual(Array.from(after.staged.keys()).sort(), ['D2', 'D4']);
});

test('the fold line and Send say how many', () => {
  const board = (n) => ({ needsYou: Array.from({ length: n }, (_, i) => question(`D${i}`)) });
  assert.strictEqual(page.itemsHeader(board(0)), 'Items: nothing needs you');
  assert.strictEqual(page.itemsHeader(board(1)), 'Items: 1 needs you');
  assert.strictEqual(page.itemsHeader(board(3)), 'Items: 3 need you');
  assert.strictEqual(page.sendLabel(0), 'Send 0 answers');
  assert.strictEqual(page.sendLabel(1), 'Send 1 answer');
  assert.strictEqual(page.sendLabel(2), 'Send 2 answers');
});

test("what the page can tell refuses an answer; the rest is the host's", () => {
  const s = { kind: 'claude', liveness: 'running', trust_question: false };
  assert.strictEqual(page.itemGate(s), null);
  assert.strictEqual(page.itemGate({ ...s, kind: 'codex' }), 'Codex takes typed answers only');
  assert.strictEqual(page.itemGate({ ...s, liveness: 'missing' }), 'not running');
  assert.strictEqual(page.itemGate({ ...s, liveness: { exited: { code: 0 } } }), 'not running');
  assert.strictEqual(page.itemGate({ ...s, trust_question: true }), 'at a prompt');
  assert.strictEqual(page.itemGate(undefined), 'not running');
});

test('a waiting item and a fired wait are worded as on the Mac', () => {
  const at = new Date(2026, 11, 4, 9, 5).getTime();
  assert.strictEqual(page.itemTime(at), 'Dec 4 09:05');
  assert.strictEqual(
    page.waitLine({ waits_on: { due_ms: at, event: 'the deploy', ticket: { ticket: 't7', what: 'decision' }, next: 'x' } }),
    'until Dec 4 09:05 or on ticket t7 (decision) or on the deploy (a note; does not fire)',
  );
  assert.strictEqual(page.waitLine({ waits_on: { ticket: { ticket: 't7', host: 'studio', what: 'done' }, next: 'x' } }), 'on ticket t7 on studio (done)');
  assert.strictEqual(page.waitLine({ waits_on: { due_ms: at, due_fired_ms: at, ticket: { ticket: 't7', what: 'decision' }, next: 'x' } }), 'until Dec 4 09:05');
  const fired = { waits_on: { ticket: { ticket: 't7', fired: 'line', sent_ms: null } } };
  assert.strictEqual(page.firedDelivery(fired, false), 'waits to reach the agent');
  assert.strictEqual(page.firedDelivery({ waits_on: { ticket: { fired: 'line', sent_ms: 5 } } }, false), 'sent, not yet carried out');
  assert.strictEqual(page.firedDelivery(fired, true), 'not delivered to Codex');
});

test('the boards kept open are read from what was stored', () => {
  assert.deepStrictEqual(page.readItemsOpen(['ops', 3, null, 'b']), ['ops', 'b']);
  assert.deepStrictEqual(page.readItemsOpen({ ops: true }), []);
  assert.deepStrictEqual(page.readItemsOpen(null), []);
});

test('a route fills a standing agent name', () => {
  assert.deepStrictEqual(page.route(page.API.items, 'ops'), { method: 'GET', path: '/api/v1/standing/ops/items' });
  assert.deepStrictEqual(page.route(page.API.answer, 'a b'), { method: 'POST', path: '/api/v1/standing/a%20b/items/answer' });
});

// --- how often the page asks

/** Timers that fire as `pass` moves the clock, with every promise settled between. */
function fakeClock() {
  let at = 0;
  let timers = [];
  const settle = async () => { for (let i = 0; i < 20; i += 1) await null; };
  return {
    now: () => at,
    later: (work, ms) => { timers.push({ at: at + ms, work }); },
    async pass(ms) {
      const end = at + ms;
      await settle();
      for (;;) {
        const next = timers.filter((t) => t.at <= end).sort((a, b) => a.at - b.at)[0];
        if (!next) break;
        timers = timers.filter((t) => t !== next);
        at = Math.max(at, next.at);
        next.work();
        await settle();
      }
      at = end;
    },
  };
}

test('the gap between list reloads grows with what one costs', () => {
  assert.strictEqual(page.listGap(0), 3000, 'before the first');
  assert.strictEqual(page.listGap(10), 3000, 'nine projects');
  assert.strictEqual(page.listGap(15), 3000);
  assert.strictEqual(page.listGap(31), 6200, 'thirty projects');
  assert.strictEqual(page.listGap(61), 12200, 'sixty projects');
  for (const requests of [1, 10, 31, 61, 400]) {
    assert.ok((60000 / page.listGap(requests)) * requests <= 300, `${requests} requests a reload`);
  }
});

test('asks share one run at a time, spaced, with the last change never missed', async () => {
  const clock = fakeClock();
  const starts = [];
  let takes = 0;
  let gap = 3000;
  const reads = page.spaced(() => gap, () => {
    starts.push(clock.now());
    return new Promise((done) => { clock.later(done, takes); });
  }, clock.now, clock.later);
  for (let i = 0; i < 5; i += 1) reads.ask();
  await clock.pass(100);
  assert.deepStrictEqual(starts, [0], 'the first goes at once, and once');
  for (let i = 0; i < 5; i += 1) reads.ask();
  await clock.pass(2800);
  assert.deepStrictEqual(starts, [0]);
  await clock.pass(10000);
  assert.deepStrictEqual(starts, [0, 3000], 'the rest share one');

  // At 12.9 s: a slow run, asked again during it, is followed by one more.
  takes = 5000;
  reads.ask();
  await clock.pass(1000);
  reads.ask();
  reads.ask();
  await clock.pass(3900);
  assert.deepStrictEqual(starts.slice(2), [12900], 'never two at once');
  await clock.pass(20000);
  assert.deepStrictEqual(starts.slice(2), [12900, 17900]);

  // The reader's own action does not wait, and the gap starts there.
  takes = 0;
  gap = 12000;
  reads.atOnce();
  await clock.pass(1000);
  reads.ask();
  reads.atOnce();
  await clock.pass(30000);
  assert.deepStrictEqual(starts.slice(4), [37800, 38800], 'an action takes the waiting ask with it');
});

test('a run that fails does not stop the next', async () => {
  const clock = fakeClock();
  let runs = 0;
  const reads = page.spaced(() => 1000, () => { runs += 1; throw new Error('no'); }, clock.now, clock.later);
  await reads.atOnce();
  reads.ask();
  await clock.pass(1000);
  assert.strictEqual(runs, 2);
});

test('a frame asks for the list, the open session, both or neither', () => {
  const wants = (kind, id, open = 's1', standing = false) => {
    const { list, session } = page.frameWants({ type: 'changed', resource: { kind, id } }, open, standing);
    return [list, session];
  };
  assert.deepStrictEqual(wants('draft', 's1'), [false, false]);
  assert.deepStrictEqual(wants('tickets', ''), [false, false]);
  for (const kind of ['screen', 'conversation']) {
    assert.deepStrictEqual(wants(kind, 's1'), [false, true], kind);
    assert.deepStrictEqual(wants(kind, 's2'), [false, false], kind);
    assert.deepStrictEqual(wants(kind, 's1', null), [false, false], kind);
  }
  assert.deepStrictEqual(wants('run_output', 's1/3'), [false, true]);
  assert.deepStrictEqual(wants('run_output', 's10/3'), [false, false]);
  assert.deepStrictEqual(wants('standing_items', 'ops', 's1', true), [false, true]);
  assert.deepStrictEqual(wants('standing_items', 'ops'), [false, false]);
  for (const kind of ['file', 'ticket', 'diff', 'find']) assert.deepStrictEqual(wants(kind, 's1'), [false, false], kind);
  for (const kind of ['session', 'runs']) {
    assert.deepStrictEqual(wants(kind, 's1'), [true, true], kind);
    assert.deepStrictEqual(wants(kind, 's2'), [true, false], kind);
    assert.deepStrictEqual(wants(kind, 's1', null), [true, false], kind);
  }
  for (const kind of ['project', 'space', 'set', 'projects', 'spaces', 'sets', 'sessions', 'waiting']) {
    assert.deepStrictEqual(wants(kind, 'p1'), [true, false], kind);
  }
  assert.deepStrictEqual(page.frameWants({ type: 'resync_required' }, 's1', false), { list: true, session: true });
  assert.deepStrictEqual(page.frameWants({ type: 'resync_required' }, null, false), { list: true, session: false });
});

test('a hold is what the host says, within bounds, and doubles on each refusal', () => {
  assert.strictEqual(page.holdMs('7'), 7000);
  assert.strictEqual(page.holdMs(' 7 '), 7000);
  assert.strictEqual(page.holdMs('0'), 1000, 'never none at all');
  assert.strictEqual(page.holdMs('3600'), 60000);
  for (const junk of [null, undefined, '', '-5', '1.5', 'soon', 'Wed, 16 Dec 2026 21:37:00 GMT']) {
    assert.strictEqual(page.holdMs(junk), 15000, String(junk));
  }
  assert.strictEqual(page.nextHold(0, '2'), 2000);
  assert.strictEqual(page.nextHold(2000, '2'), 4000);
  assert.strictEqual(page.nextHold(4000, '20'), 20000, 'the host may ask for more');
  assert.strictEqual(page.nextHold(40000, '2'), 60000);
  assert.strictEqual(page.nextHold(60000, null), 60000);
});

test('the back-off ends on a success asked after the last refusal, and not before', async () => {
  const clock = fakeClock();
  const said = [];
  const resumed = [];
  const hold = page.backOff(clock.now, clock.later, { resume: () => resumed.push(clock.now()), changed: (on) => said.push(on) });
  assert.deepStrictEqual([hold.closed(), hold.slowed()], [false, false]);
  hold.ended(hold.turn());
  assert.deepStrictEqual(said, [], 'nothing to end');

  const first = hold.turn();
  hold.refused(first, '2');
  hold.refused(first, '2');
  hold.ended(first);
  assert.deepStrictEqual([hold.closed(), hold.slowed()], [true, true], 'two asked together are one refusal, and an old success ends nothing');
  await clock.pass(1999);
  assert.deepStrictEqual([hold.closed(), resumed], [true, []]);
  await clock.pass(1);
  assert.deepStrictEqual([hold.closed(), hold.slowed(), resumed], [false, true, [2000]], 'asking again, still slow');
  hold.refused(hold.turn(), '2');
  await clock.pass(4000);
  assert.deepStrictEqual(resumed, [2000, 6000], 'twice as long');
  hold.ended(hold.turn());
  assert.deepStrictEqual([hold.slowed(), said.at(-1)], [false, false]);
  hold.refused(hold.turn(), '2');
  await clock.pass(2000);
  assert.deepStrictEqual(resumed, [2000, 6000, 8000], 'from the start again');
});

test('a reload of 61 requests refused partway finishes by itself', async () => {
  // The host's window: 600 a minute, its wait until 60 are free again.
  // Something else of the same device keeps spending it.
  const run = async (spread, others) => {
    const clock = fakeClock();
    const stamps = [];
    const admit = () => {
      while (stamps.length && clock.now() - stamps[0] >= 60000) stamps.shift();
      if (stamps.length >= 600) return Math.max(1, Math.ceil((stamps[59] + 60000 - clock.now()) / 1000));
      stamps.push(clock.now());
      return 0;
    };
    for (let i = 0; i < 580; i += 1) stamps.push((i - 580) * spread);
    if (others) {
      const spend = () => { admit(); clock.later(spend, others); };
      spend();
    }
    const refusedAt = [];
    let done = null;
    const hold = page.backOff(clock.now, clock.later, { resume: () => reads.ask(), changed: () => {} });
    const reads = page.spaced(() => page.listGap(61), () => {
      const turn = hold.turn();
      for (let i = 0; i < 61; i += 1) {
        const wait = admit();
        if (wait) {
          refusedAt.push(i);
          hold.refused(turn, String(wait));
          return;
        }
      }
      hold.ended(turn);
      done = clock.now();
    }, clock.now, clock.later);
    reads.ask();
    await clock.pass(10 * 60000);
    return { refusedAt, done, slowed: hold.slowed() };
  };
  const alone = await run(0, 0);
  assert.deepStrictEqual(alone.refusedAt, [20], 'refused partway once');
  assert.ok(alone.done !== null && alone.done <= 61000, `done at ${alone.done}`);
  assert.strictEqual(alone.slowed, false);
  // 500 a minute from elsewhere: what is free when the host's wait ends
  // is spent again before the reload is through, until the wait doubles.
  const shared = await run(100, 120);
  assert.ok(shared.refusedAt.length >= 2 && shared.done !== null, JSON.stringify(shared));
  assert.strictEqual(shared.slowed, false);
});

test('Codex moves from pane to conversation and a live rollout can grow without a hook', () => {
  const entry = { kind: 'codex', card: 'working' };
  assert.strictEqual(page.conversationRead(entry, null), 'pane');
  entry.resume_id = 'thread';
  assert.strictEqual(page.conversationRead(entry, page.entryMark(entry)), 'read');
  const idle = { ...entry, card: 'idle' };
  assert.strictEqual(page.conversationRead(idle, page.entryMark(entry)), 'read');
  assert.strictEqual(page.conversationRead(idle, page.entryMark(idle)), 'keep');
  assert.strictEqual(page.conversationRead({ ...entry, kind: 'shell' }, null), 'pane');
});

test('a bound Codex terminal stays visible across refreshes until the reader switches back', () => {
  for (const card of ['working', 'idle']) {
    const entry = { kind: 'codex', card, resume_id: 'thread' };
    assert.strictEqual(page.conversationRead(entry, page.entryMark(entry), true), 'pane');
    assert.strictEqual(page.conversationRead(entry, null, true), 'pane');
    assert.strictEqual(page.conversationRead(entry, null, false), 'read');
  }
});
