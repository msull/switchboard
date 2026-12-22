// Switchboard's web page: pair a browser from the pairing window's QR,
// list the sessions (live ones by default, waiting first, narrowed by
// state, kind, project and a name search), read one (a Claude Code or Codex
// session as its conversation, a command or service as its runs with
// the chosen run's output or, while it runs, its screen, anything else
// as its screen), reply, and list the files pinned in the host's sets;
// and, in a second section, list Dispatch's tickets and show one with
// its pending decisions, read only.
// It speaks the remote port's /api/v1 as a native client does, with
// two differences: the token is a cookie this script never sees, and
// changes arrive by polling, the events socket only hastening them.
// Text from the host is set with textContent only, never as markup;
// an agent's answer is drawn as Markdown by this file's own reader,
// which makes its elements one by one and never parses HTML.
'use strict';

// Every route the page calls, method and path. A host test reads this
// table and checks that each one is served.
const API = {
  info: 'GET /api/v1/info',
  pair: 'POST /api/v1/pair',
  me: 'GET /api/v1/me',
  projects: 'GET /api/v1/projects',
  sessions: 'GET /api/v1/projects/{id}/sessions',
  waiting: 'GET /api/v1/waiting',
  conversation: 'GET /api/v1/sessions/{id}/conversation',
  screen: 'GET /api/v1/sessions/{id}/screen',
  session: 'GET /api/v1/sessions/{id}',
  runs: 'GET /api/v1/sessions/{id}/runs',
  runOutput: 'GET /api/v1/sessions/{id}/runs/{n}/output',
  send: 'POST /api/v1/sessions/{id}/send',
  events: 'GET /api/v1/events',
  spaces: 'GET /api/v1/spaces',
  sets: 'GET /api/v1/spaces/{id}/sets',
  tickets: 'GET /api/v1/dispatch/tickets',
  ticket: 'GET /api/v1/dispatch/tickets/{ticket}',
  items: 'GET /api/v1/standing/{name}/items',
  answer: 'POST /api/v1/standing/{name}/items/answer',
};

const STORE_KEY = 'switchboard-host';
const POLL_FAST_MS = 3000;
const POLL_SLOW_MS = 20000;
const SOCKET_RETRY_MS = 5000;
const SOCKET_RETRY_MAX_MS = 60000;
// The open session is read again at most this often while it moves.
const SESSION_GAP_MS = 1000;
// What each request of a list reload adds to the gap before the next
// one, which holds the reloads to 300 requests a minute, half of what
// the host allows a device.
const LIST_REQUEST_MS = 200;
// How long the page asks for nothing after a 429: what the host says,
// else the default, held between the two bounds so that a
// `Retry-After: 0` is still a wait and a long one does not strand it.
const HOLD_DEFAULT_MS = 15000;
const HOLD_MAX_MS = 60000;
const HOLD_MIN_MS = 1000;
// Turns per conversation page: the host's default, small enough for a
// phone, where a page at the host's cap could be 640 KiB.
const TURNS_PER_PAGE = 20;

// --- pure parts, tested with node --test

/** The invite in a URL fragment, `#code=…&key=…&id=…`, or null. */
function parseFragment(hash) {
  const text = (hash || '').replace(/^#/, '');
  const fields = {};
  for (const pair of text.split('&')) {
    const at = pair.indexOf('=');
    if (at <= 0) continue;
    try {
      fields[pair.slice(0, at)] = decodeURIComponent(pair.slice(at + 1));
    } catch (_) {
      return null;
    }
  }
  if (!fields.code || !fields.key || !fields.id) return null;
  return { code: fields.code, key: fields.key.toLowerCase(), id: fields.id.toLowerCase() };
}

/** "Safari on iPhone", from the user agent; the host shows it. */
function deviceName(ua, touchPoints) {
  ua = ua || '';
  let browser = 'Safari';
  if (/Edg\//.test(ua)) browser = 'Edge';
  else if (/Chrome\/|CriOS\//.test(ua)) browser = 'Chrome';
  else if (/Firefox\/|FxiOS\//.test(ua)) browser = 'Firefox';
  else if (!/Safari\//.test(ua)) return 'Browser';
  let device = null;
  if (/iPhone/.test(ua)) device = 'iPhone';
  else if (/iPad/.test(ua) || (/Macintosh/.test(ua) && touchPoints > 1)) device = 'iPad';
  else if (/Android/.test(ua)) device = 'Android';
  else if (/Macintosh|Mac OS X/.test(ua)) device = 'Mac';
  else if (/Windows/.test(ua)) device = 'Windows';
  else if (/Linux/.test(ua)) device = 'Linux';
  return device ? `${browser} on ${device}` : 'Browser';
}

/**
 * What a 401 means, told from `/info`, which answers anyone: the host
 * this page paired with, under the same key, no longer knows the device
 * ("removed"); a different key or id ("changed"); no answer
 * ("unreachable"); or nothing was ever paired here ("unpaired").
 */
function inferUnauthorized(stored, info) {
  if (!stored) return 'unpaired';
  if (!info) return 'unreachable';
  const same = String(info.server_id).toLowerCase() === stored.server_id
    && String(info.spki_sha256).toLowerCase() === stored.spki_sha256;
  return same ? 'removed' : 'changed';
}

/**
 * Whether a reply at `next` may replace what is held at `held`: a
 * restarted host (a new epoch) always may; otherwise only a revision at
 * or past the held one, so a late reply never undoes a newer one.
 */
function isCurrent(held, next) {
  if (!held) return true;
  if (held.epoch !== next.epoch) return true;
  return next.revision >= held.revision;
}

/** Whether two `{epoch, revision}` marks are both there and equal. */
function sameMark(a, b) {
  return Boolean(a && b) && a.epoch === b.epoch && a.revision === b.revision;
}

// The list's choices: which sessions show and in what order.
const VIEW_KEY = 'switchboard-list';
const STATES = ['live', 'waiting', 'ended', 'all'];
const KINDS = ['all', 'claude', 'codex', 'shell', 'command', 'service'];
const SORTS = ['waiting', 'recent', 'project', 'name'];
const DEFAULT_VIEW = Object.freeze({ state: 'live', kind: 'all', projects: Object.freeze([]), sort: 'waiting' });

/**
 * The list's choices from what storage held, which may be anything:
 * each field that is missing, mistyped or unknown takes its default.
 */
function readView(raw) {
  const v = raw && typeof raw === 'object' && !Array.isArray(raw) ? raw : {};
  return {
    state: STATES.includes(v.state) ? v.state : DEFAULT_VIEW.state,
    kind: KINDS.includes(v.kind) ? v.kind : DEFAULT_VIEW.kind,
    projects: Array.isArray(v.projects) ? v.projects.filter((p) => typeof p === 'string') : [...DEFAULT_VIEW.projects],
    sort: SORTS.includes(v.sort) ? v.sort : DEFAULT_VIEW.sort,
  };
}

/**
 * Whether the pane runs. Liveness is the string `running`, or `missing`,
 * or an object for an exited pane; only the first is live, whatever the
 * card says.
 */
function isLive(s) {
  return s.liveness === 'running';
}

/**
 * When the session last did anything, in milliseconds: the latest of
 * the pane printing, the record being seen, and the agent stopping. An
 * ended session has only the last two. A standing agent's `listed_ms`,
 * when the host sends it, replaces them all: a wake with nothing to say
 * does not move the row.
 */
function recencyMs(s) {
  if (s.listed_ms != null) return s.listed_ms;
  return Math.max(s.last_activity_ms || 0, s.last_seen_ms || 0, s.last_stop_at_ms || 0);
}

/**
 * The line under an answer a standing agent's silent wakes left in
 * place: `no update ×4, last 17:56`, the time local; no time, no `last`.
 */
function silentLine(silent) {
  const count = `no update ×${silent.count}`;
  if (silent.last_ms == null) return count;
  const at = new Date(silent.last_ms);
  const two = (n) => String(n).padStart(2, '0');
  return `${count}, last ${two(at.getHours())}:${two(at.getMinutes())}`;
}

function passesState(s, state) {
  if (state === 'live') return isLive(s);
  if (state === 'waiting') return !!s.waiting;
  if (state === 'ended') return !isLive(s);
  return true;
}

const SORTERS = {
  // `arrangeSessions` coerces `waiting` to a boolean, so subtracting is safe.
  waiting: (a, b) => (b.session.waiting - a.session.waiting) || (recencyMs(b.session) - recencyMs(a.session)),
  recent: (a, b) => recencyMs(b.session) - recencyMs(a.session),
  project: (a, b) => a.project.name.localeCompare(b.project.name) || (recencyMs(b.session) - recencyMs(a.session)),
  name: (a, b) => String(a.session.name).localeCompare(String(b.session.name)),
};

/**
 * The sessions to show under `view` and the `search` text, one flat
 * list with each row's project: state, kind and projects narrow it (a
 * selection naming no project that exists means all), then a
 * case-insensitive match on the name. The host's order breaks every tie,
 * so rows that compare equal never reshuffle. `hiddenWaiting` counts
 * the waiting sessions any of that hid.
 */
function arrangeSessions(projects, sessionsByProject, view, search) {
  const known = new Set(projects.map((p) => p.id));
  const picked = new Set(view.projects.filter((id) => known.has(id)));
  const needle = (search || '').trim().toLowerCase();
  const all = [];
  for (const project of projects) {
    for (const s of sessionsByProject[project.id] || []) {
      all.push({ project, session: { ...s, waiting: !!s.waiting } });
    }
  }
  const rows = all.filter(({ project, session }) => passesState(session, view.state)
    && (view.kind === 'all' || session.kind === view.kind)
    && (picked.size === 0 || picked.has(project.id))
    && (!needle || String(session.name).toLowerCase().includes(needle)));
  const shown = new Set(rows);
  const hiddenWaiting = all.filter((r) => r.session.waiting && !shown.has(r)).length;
  const sorter = SORTERS[view.sort] || SORTERS.waiting;
  const sorted = rows
    .map((row, i) => ({ row, i }))
    .sort((a, b) => sorter(a.row, b.row) || (a.i - b.i))
    .map((x) => x.row);
  return { rows: sorted, total: all.length, shown: sorted.length, hiddenWaiting };
}

/**
 * What an empty list says: nothing at all, nothing live under the
 * default view (which is also what the host's first moments look like,
 * before it has listed its panes), or nothing matching.
 */
function emptyText(result, view, search) {
  if (result.total === 0) return 'No sessions.';
  const isDefault = view.state === 'live' && view.kind === 'all'
    && view.projects.length === 0 && !(search || '').trim();
  if (isDefault) return `No live sessions; ${result.total} not running.`;
  return 'Nothing matches these filters.';
}

/**
 * How many of the band's choices differ from the defaults. A stored
 * project that no longer exists narrows nothing, so it does not count.
 */
function changedCount(view, projects) {
  const known = new Set(projects.map((p) => p.id));
  return ['state', 'kind', 'sort'].filter((k) => view[k] !== DEFAULT_VIEW[k]).length
    + (view.projects.some((id) => known.has(id)) ? 1 : 0);
}

/** "just now", "5 min ago", "3 h ago", "2 d ago". */
function sinceText(ms, now) {
  if (ms == null) return '';
  const secs = Math.max(0, Math.floor((now - ms) / 1000));
  if (secs < 60) return 'just now';
  if (secs < 3600) return `${Math.floor(secs / 60)} min ago`;
  if (secs < 86400) return `${Math.floor(secs / 3600)} h ago`;
  return `${Math.floor(secs / 86400)} d ago`;
}

/**
 * A route from the table with its `{id}` or `{ticket}` and its `{n}`
 * filled. A ticket's id and a standing agent's name have their own
 * placeholders so a reader of the table, the host test among them, can
 * tell them from a project's or session's.
 */
function route(entry, id, n) {
  const [method, path] = entry.split(' ');
  const encoded = encodeURIComponent(id || '');
  return {
    method,
    path: path
      .replace('{id}', encoded)
      .replace('{ticket}', encoded)
      .replace('{name}', encoded)
      .replace('{n}', encodeURIComponent(n == null ? '' : String(n))),
  };
}

/** Whether a session keeps runs: a command or a service. */
function hasRuns(s) {
  return s.kind === 'command' || s.kind === 'service';
}

/**
 * The run to show: the one numbered `picked` while the listing still
 * holds it (the host keeps only the last runs), else the newest, or
 * null when there are none.
 */
function defaultRun(runs, picked) {
  const list = runs || [];
  if (picked != null) {
    const chosen = list.find((r) => r.n === picked);
    if (chosen) return chosen;
  }
  let newest = null;
  for (const r of list) if (!newest || r.n > newest.n) newest = r;
  return newest;
}

/** `1.2 s`, `45 s`, `3 min 2 s`, `1 h 4 min`, as the Mac's run list says. */
function durationText(ms) {
  const secs = Math.floor(Math.max(0, ms) / 1000);
  if (secs < 10) return `${(Math.max(0, ms) / 1000).toFixed(1)} s`;
  if (secs < 60) return `${secs} s`;
  if (secs < 3600) return `${Math.floor(secs / 60)} min ${secs % 60} s`;
  return `${Math.floor(secs / 3600)} h ${Math.floor((secs % 3600) / 60)} min`;
}

/**
 * A run's row in the words of the Mac's run list: `Run 3`, then when it
 * started, how long it took (so far, while open) and how it ended:
 * `running`, `ok`, `exit 2`, or `killed` for one closed with no code
 * (its pane was found gone). `artifacts` are file names only.
 */
function runRow(run, now) {
  let verdict;
  if (run.exit === 0) verdict = 'ok';
  else if (run.exit != null) verdict = `exit ${run.exit}`;
  else if (run.ended_ms == null) verdict = 'running';
  else verdict = 'killed';
  const end = run.ended_ms == null ? now : run.ended_ms;
  return {
    label: `Run ${run.n}`,
    meta: [sinceText(run.started_ms, now), durationText(end - run.started_ms), verdict].join(' · '),
    artifacts: run.artifacts || [],
  };
}

/**
 * Whether `run`'s output must be read, given `read`, the `{n, ended_ms}`
 * of the read drawn (or null): when another run or nothing was read,
 * while the run is open (its log grows without moving any revision the
 * page sees), and once more when it closed since.
 */
function needsOutput(read, run) {
  if (!read || read.n !== run.n) return true;
  if (run.ended_ms == null) return true;
  return read.ended_ms !== run.ended_ms;
}

/**
 * The query for a conversation page: the last turns, or those ending
 * before turn `before`.
 */
function conversationQuery(before) {
  const anchor = before ? `before=${before}` : 'from=last';
  return `?${anchor}&limit=${TURNS_PER_PAGE}`;
}

/**
 * The turns held after a page arrives, ordered by number `n`. A page's
 * turn replaces a held one of the same number; held turns past the
 * conversation's `total` are gone; a page that starts past the turn
 * after the last held one replaces them all, since keeping them would
 * show a stale middle as if nothing were missing, and so does a page
 * that ends short of the turn before the first held one.
 */
function mergeTurns(held, page) {
  const turns = page.turns || [];
  let kept = (held || []).filter((t) => page.total == null || t.n <= page.total);
  if (turns.length === 0) return kept;
  const highest = kept.length ? kept[kept.length - 1].n : 0;
  if (turns[0].n > highest + 1) kept = [];
  // The same on the low side: a page ending short of the first held
  // turn would leave a gap below it.
  if (kept.length && turns[turns.length - 1].n < kept[0].n - 1) kept = [];
  const byNumber = new Map(kept.map((t) => [t.n, t]));
  for (const t of turns) byNumber.set(t.n, t);
  return [...byNumber.values()].sort((a, b) => a.n - b.n);
}

/**
 * What a session's entry is compared by, to tell whether the open
 * conversation needs reading again: `key` is the whole entry but
 * `quiet_secs`, which ages with the clock (the host's revision leaves it
 * out too), and `notes` with `truncated`, since the list cuts long notes
 * shorter than the session read alone does and says so; `card` and
 * `stop` mark a turn's boundary.
 */
function entryMark(s) {
  return {
    key: JSON.stringify({ ...s, quiet_secs: undefined, notes: undefined, truncated: undefined }),
    card: s.card,
    stop: s.last_stop_at_ms,
  };
}

/** Codex starts with a pane until it writes its first rollout. Its
 * active turn can grow without a hook or a change to the card. */
function conversationRead(session, previous, terminal = false) {
  if (session.kind === 'codex') {
    if (terminal || !session.resume_id) return 'pane';
    if (session.card === 'working') return 'read';
  } else if (session.kind !== 'claude') {
    return 'pane';
  }
  return previous && previous.key === entryMark(session).key ? 'keep' : 'read';
}

/**
 * Whether the entry crossed a turn's boundary between two marks: its
 * card or its last stop changed. False when either mark is unknown.
 */
function turnBoundary(prev, next) {
  if (!prev || !next) return false;
  return prev.card !== next.card || prev.stop !== next.stop;
}

/**
 * The turn to ask for the turns before, or null when nothing is held or
 * the first turn already is.
 */
function earlierBefore(turns) {
  if (!turns || turns.length === 0) return null;
  const lowest = turns[0].n;
  return lowest > 1 ? lowest : null;
}

/**
 * The file pins of every set, in `spaces` order and then each listing's
 * order, as `{set, space, rows}` with a row `{path, project}` per pin.
 * The host already leaves out the pins of Dispatch's worker records,
 * but the page's project list follows the scope it asked for, so a
 * pin is kept only when its project is in that list too; rows go top to
 * bottom, then left to right, as the Mac places the cards; a set left
 * with no rows, and a rule set, whose cards are the host's to choose,
 * is dropped.
 */
function pinGroups(spaces, setsBySpace, projects) {
  const byId = new Map(projects.map((p) => [p.id, p]));
  const groups = [];
  for (const space of spaces) {
    for (const set of setsBySpace[space.id] || []) {
      if (set.rule) continue;
      const pins = (set.items || []).filter((pin) => pin.target && pin.target.file && byId.has(pin.target.file.project));
      // `sort` is stable, so cards in one place keep their stored order.
      const at = (pin) => pin.rect || { x: 0, y: 0 };
      pins.sort((a, b) => (at(a).y - at(b).y) || (at(a).x - at(b).x));
      const rows = pins.map((pin) => ({ path: pin.target.file.path, project: byId.get(pin.target.file.project) }));
      if (rows.length > 0) groups.push({ set, space, rows });
    }
  }
  return groups;
}

/**
 * What the reply box holds once a send of `sent` (already trimmed) has
 * succeeded: what was typed after it, nothing if there is none, or the
 * whole box if it no longer starts with the sent text.
 */
function afterSend(box, sent) {
  const rest = box.trimStart();
  if (!rest.startsWith(sent)) return box;
  const typed = rest.slice(sent.length);
  return typed.trim() === '' ? '' : typed;
}

// --- the Tickets section's pure parts

/**
 * Whether an events frame is about the ticket collection alone. A
 * frame with no resource (`resync_required`) is not.
 */
function ticketsOnly(frame) {
  return !!(frame && frame.resource && frame.resource.kind === 'tickets');
}

/**
 * How long until the next poll: `pollMs`, or, when a frame hinted at a
 * change, what is left of the 3 s since the last poll began, so frames
 * never bring polls closer than that; never below 0.
 */
function nextDelay(now, polledAt, hinted, pollMs) {
  return hinted ? waitLeft(now, polledAt, POLL_FAST_MS) : pollMs;
}

// --- how often the page asks

/** What is left of `gapMs` since `startedAt` (null: never); never below 0. */
function waitLeft(now, startedAt, gapMs) {
  return startedAt == null ? 0 : Math.max(0, startedAt + gapMs - now);
}

/**
 * The least time between two list reloads' starts, when a reload makes
 * `requests` requests: one for the projects and one for each of them.
 */
function listGap(requests) {
  return Math.max(POLL_FAST_MS, requests * LIST_REQUEST_MS);
}

/**
 * Runs `run` for many asks: one at a time, starts at least `gapMs()`
 * apart, and an ask during a run gives one more after it, so the last
 * change is never missed. `atOnce` does not wait for the gap, though
 * the next start is measured from it; during a run it is that run. Its
 * promise resolves when the run ends, failed or not.
 */
function spaced(gapMs, run, now, later) {
  let startedAt = null;
  let running = null;
  let wanted = false;
  // The wait that may start a run; null when none may.
  let waiting = null;
  const start = () => {
    waiting = null;
    wanted = false;
    startedAt = now();
    running = Promise.resolve().then(run).catch(() => null).then(() => {
      running = null;
      if (wanted) wait();
    });
    return running;
  };
  const wait = () => {
    if (waiting) return;
    const mine = {};
    waiting = mine;
    later(() => { if (waiting === mine) start(); }, waitLeft(now(), startedAt, gapMs()));
  };
  return {
    ask() {
      if (running) wanted = true;
      else wait();
    },
    atOnce: () => running || start(),
  };
}

// What a device reads by itself rather than in the list: a frame about
// one says nothing the list shows.
const CONTENT_KINDS = new Set(['screen', 'conversation', 'run_output', 'standing_items', 'file', 'ticket', 'diff', 'find']);

/**
 * What an events frame asks this page to read again: the list, and the
 * session `open` (null when none is; `openStanding` when it is a
 * standing agent, whose items have frames of their own). The tickets
 * are the poll's, and the page draws no draft.
 */
function frameWants(frame, open, openStanding) {
  if (!frame.resource) return { list: true, session: Boolean(open) };
  const { kind, id } = frame.resource;
  const about = (kinds) => Boolean(open) && kinds.includes(kind) && id === open;
  if (kind === 'draft' || kind === 'tickets') return { list: false, session: false };
  if (CONTENT_KINDS.has(kind)) {
    const session = about(['screen', 'conversation'])
      || (kind === 'run_output' && Boolean(open) && String(id).startsWith(`${open}/`))
      || (kind === 'standing_items' && Boolean(open) && Boolean(openStanding));
    return { list: false, session };
  }
  return { list: true, session: about(['session', 'runs']) };
}

/** How long a 429 asks to wait, from its `Retry-After` in seconds. */
function holdMs(header) {
  const text = String(header == null ? '' : header).trim();
  if (!/^\d+$/.test(text)) return HOLD_DEFAULT_MS;
  return Math.min(HOLD_MAX_MS, Math.max(HOLD_MIN_MS, Number(text) * 1000));
}

/**
 * The hold after a refusal: what the host says, and after an earlier
 * hold of `heldMs` (0: none) at least twice that. A reload that needs
 * more requests than the host had free again would otherwise be refused
 * partway every time.
 */
function nextHold(heldMs, header) {
  return Math.min(HOLD_MAX_MS, Math.max(holdMs(header), heldMs * 2));
}

/**
 * The page's back-off after a 429. While `closed` nothing is to be
 * asked; `resume` runs when that has passed. `slowed` outlasts it, with
 * `changed(true)` said, until `ended`: a whole reload went through.
 * Both a refusal and a success name the `turn` they were asked in, so
 * one asked before the last refusal neither lengthens the hold nor ends
 * it.
 */
function backOff(now, later, { resume, changed }) {
  let turn = 0;
  let heldMs = 0;
  let until = null;
  const open = (mine) => {
    if (turn !== mine || heldMs === 0) return;
    const left = until - now();
    // A timer may come a little early.
    if (left > 0) later(() => open(mine), Math.ceil(left));
    else resume();
  };
  return {
    turn: () => turn,
    closed: () => heldMs > 0 && now() < until,
    slowed: () => heldMs > 0,
    refused(asked, header) {
      if (asked !== turn) return;
      turn += 1;
      heldMs = nextHold(heldMs, header);
      until = now() + heldMs;
      const mine = turn;
      later(() => open(mine), heldMs);
      changed(true);
    },
    ended(asked) {
      if (asked !== turn || heldMs === 0) return;
      heldMs = 0;
      changed(false);
    },
  };
}

/**
 * Whether the tickets drawn need reading again: nothing is held, the
 * host's mark moved (another epoch or revision), or another ticket is
 * open than the one read.
 */
function ticketsStale(held, mark, open) {
  if (!held) return true;
  if (held.epoch !== mark.epoch || held.revision !== mark.revision) return true;
  return (held.ticket || null) !== (open || null);
}

/**
 * The index's rows: the tickets not closed, grouped by project in the
 * host's order, and the closed ones apart, newest change first.
 */
function ticketGroups(listing) {
  const groups = [];
  const byProject = new Map();
  const closed = [];
  for (const t of (listing && listing.tickets) || []) {
    if (t.state === 'closed') {
      closed.push(t);
      continue;
    }
    let group = byProject.get(t.project);
    if (!group) {
      group = { project: t.project, tickets: [] };
      byProject.set(t.project, group);
      groups.push(group);
    }
    group.tickets.push(t);
  }
  closed.sort((a, b) => (b.updated_ms || 0) - (a.updated_ms || 0));
  return { groups, closed };
}

/** The decisions still open: not answered, acted on or cancelled. */
function pendingDecisions(detail) {
  const settled = ['answered', 'acted', 'cancelled'];
  return ((detail && detail.decisions) || []).filter((d) => !settled.includes(d.state));
}

/**
 * The files a decision at `stage` is about. A decision names a stage
 * but no attempt, and a human gate's own attempt writes nothing, so
 * this walks back from `stage` through the ticket's `stages` to the
 * first stage with files, and takes, per context (a lane), the files of
 * its newest attempt that has any. A stage not among `stages` looks
 * only at itself.
 */
function decisionFiles(attempts, stages, stage) {
  const list = attempts || [];
  const at = (stages || []).indexOf(stage);
  const order = at < 0 ? [stage] : stages.slice(0, at + 1).reverse();
  for (const name of order) {
    const newest = new Map();
    for (const a of list) {
      if (a.stage !== name || !(a.files && a.files.length)) continue;
      const held = newest.get(a.context);
      if (!held || a.n > held.n) newest.set(a.context, a);
    }
    if (newest.size > 0) return [...newest.values()].flatMap((a) => a.files);
  }
  return [];
}

/**
 * The line above the tickets: that no runner answers (with the tickets
 * as last seen, or none seen since the app started), that there are
 * none, or nothing.
 */
function ticketsNotice(listing) {
  const any = ((listing && listing.tickets) || []).length > 0;
  if (!listing || !listing.connected) {
    return any
      ? 'Dispatch is not running on the host. These are the tickets as last seen.'
      : 'Dispatch is not running on the host, and Switchboard has seen no tickets since it started.';
  }
  return any ? '' : 'No tickets.';
}

// --- an agent's answer as Markdown
//
// The page's own small Markdown reader. `parseMarkdown` returns plain
// objects whose tags are this file's constants, never taken from the
// text, and `renderAnswer` makes them with `createElement` and text
// nodes only, so nothing from the host is ever read as markup. Every
// pass is linear in the text: quotes and lists nest to `MD_DEPTH`
// levels (each level reads its lines once), at most `MD_DEPTH` inline
// frames are open at once, a code span's closer is looked up rather
// than searched for, and a link's address is scanned over a bounded
// stretch.

const MD_DEPTH = 16;
const MD_DEST_MAX = 2048;
const MD_PARENS_MAX = 32;
const MD_HEADINGS = ['h1', 'h2', 'h3', 'h4', 'h5', 'h6'];
// A left column takes no class: left is what a cell is anyway.
const MD_ALIGN = { center: 'align-center', right: 'align-right' };
/** Every element `renderAnswer` may make. */
const MD_TAGS = new Set([
  'p', ...MD_HEADINGS, 'pre', 'code', 'blockquote', 'ul', 'ol', 'li', 'hr',
  'em', 'strong', 'a', 'div', 'table', 'thead', 'tbody', 'tr', 'th', 'td',
]);
const MD_ESCAPABLE = '!"#$%&\'()*+,-./:;<=>?@[\\]^_`{|}~';
const MD_ENTITIES = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'", nbsp: ' ' };
const MD_ENTITY = /&(?:#[xX]([0-9a-fA-F]{1,6})|#([0-9]{1,7})|(amp|lt|gt|quot|apos|nbsp));/y;
// A masked secret, `<NAME>`, is taken whole, so its underscores are
// never read as emphasis.
const MD_NAME = /<[A-Za-z_][A-Za-z0-9_]*>/y;
const MD_AUTOLINK = /<([A-Za-z][A-Za-z0-9+.-]{1,31}:[^\s<>]{0,2048})>/y;
const MD_PUNCT = /[\p{P}\p{S}]/u;
const MD_SPACE = /\s/u;

/**
 * An address that may become a link: only an absolute `http:` or
 * `https:` URL, as the URL parser reads it (which strips the tabs and
 * spaces that can disguise a `javascript:`), else null. One holding `<`
 * is refused, so a masked secret in an address stays text.
 */
function safeHref(destination) {
  if (typeof destination !== 'string' || destination.includes('<')) return null;
  let url;
  try {
    url = new URL(destination);
  } catch (_) {
    return null;
  }
  return url.protocol === 'http:' || url.protocol === 'https:' ? url.href : null;
}

function mdEntity(text, at) {
  MD_ENTITY.lastIndex = at;
  const m = MD_ENTITY.exec(text);
  if (!m) return null;
  let value;
  if (m[3]) value = MD_ENTITIES[m[3]];
  else {
    const code = m[1] ? parseInt(m[1], 16) : parseInt(m[2], 10);
    const bad = code === 0 || code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff);
    value = bad ? '�' : String.fromCodePoint(code);
  }
  return { value, end: MD_ENTITY.lastIndex };
}

/** `text` with its backslash escapes and entities read, as a link's address is. */
function mdUnescape(text) {
  let out = '';
  let from = 0;
  for (let i = 0; i < text.length; i += 1) {
    const c = text[i];
    if (c === '\\' && i + 1 < text.length && MD_ESCAPABLE.includes(text[i + 1])) {
      out += text.slice(from, i) + text[i + 1];
      i += 1;
      from = i + 1;
    } else if (c === '&') {
      const e = mdEntity(text, i);
      if (e) {
        out += text.slice(from, i) + e.value;
        i = e.end - 1;
        from = e.end;
      }
    }
  }
  return out + text.slice(from);
}

function mdSkipSpace(text, i, limit) {
  let newline = false;
  while (i < limit) {
    const c = text[i];
    if (c === ' ' || c === '\t') i += 1;
    else if (c === '\n' && !newline) {
      newline = true;
      i += 1;
    } else break;
  }
  return i;
}

/**
 * The `(destination "title")` after a link's `]`, from `at` just past
 * its `(`: the destination as read and the index past the `)`, or null.
 * It looks no further than `MD_DEST_MAX` characters and through no more
 * than `MD_PARENS_MAX` nested parentheses.
 */
function mdLinkTail(text, at) {
  const limit = Math.min(text.length, at + MD_DEST_MAX);
  let i = mdSkipSpace(text, at, limit);
  let dest;
  if (text[i] === '<') {
    let j = i + 1;
    while (j < limit && text[j] !== '>' && text[j] !== '\n' && text[j] !== '<') j += text[j] === '\\' ? 2 : 1;
    if (j >= limit || text[j] !== '>') return null;
    dest = text.slice(i + 1, j);
    i = j + 1;
  } else {
    let j = i;
    let depth = 0;
    while (j < limit) {
      const c = text[j];
      if (c === '\\' && j + 1 < limit && MD_ESCAPABLE.includes(text[j + 1])) {
        j += 2;
        continue;
      }
      if (c <= ' ' || c === '\u007f') break;
      if (c === '(') {
        depth += 1;
        if (depth > MD_PARENS_MAX) return null;
      } else if (c === ')') {
        if (depth === 0) break;
        depth -= 1;
      }
      j += 1;
    }
    if (depth !== 0 || j >= limit) return null;
    dest = text.slice(i, j);
    i = j;
  }
  const afterDest = i;
  i = mdSkipSpace(text, i, limit);
  const quote = text[i];
  if (i > afterDest && (quote === '"' || quote === "'" || quote === '(')) {
    const close = quote === '(' ? ')' : quote;
    let j = i + 1;
    while (j < limit && text[j] !== close) j += text[j] === '\\' ? 2 : 1;
    if (j >= limit) return null;
    i = mdSkipSpace(text, j + 1, limit);
  }
  if (i >= limit || text[i] !== ')') return null;
  return { dest: mdUnescape(dest), end: i + 1 };
}

/** Appends `node` to `kids`, joining it to a string before it. */
function mdAdd(kids, node) {
  if (typeof node === 'string') {
    if (node === '') return;
    const last = kids.length - 1;
    if (last >= 0 && typeof kids[last] === 'string') {
      kids[last] += node;
      return;
    }
  }
  kids.push(node);
}

/**
 * One line's or paragraph's inline Markdown, in one pass: escapes,
 * entities, code spans, emphasis, links and autolinks. Open emphasis
 * and link frames sit on a stack of at most `MD_DEPTH`; one left open
 * pours back into its parent as the text it was.
 */
function mdInline(text) {
  const root = { kids: [] };
  const stack = [];
  const top = () => (stack.length ? stack[stack.length - 1] : root);
  const add = (node) => mdAdd(top().kids, node);
  // Links never nest: a `[` still open when one is made is text. An
  // image shows its source whatever it holds, so its frame stays.
  const addLink = (href, kids) => {
    for (const f of stack) if (f.link && !f.image) f.dead = true;
    add({ tag: 'a', href, kids });
  };
  const pour = () => {
    const frame = stack.pop();
    const into = top().kids;
    mdAdd(into, frame.link ? frame.open : frame.ch.repeat(frame.len));
    for (const kid of frame.kids) mdAdd(into, kid);
  };

  // Every backtick run, by length, so a code span's closer is found
  // without scanning ahead again.
  const runs = new Map();
  const cursor = new Map();
  for (let k = text.indexOf('`'); k >= 0; k = text.indexOf('`', k)) {
    let e = k;
    while (text[e] === '`') e += 1;
    if (!runs.has(e - k)) runs.set(e - k, []);
    runs.get(e - k).push(k);
    k = e;
  }
  const closerOf = (len, after) => {
    const list = runs.get(len);
    if (!list) return -1;
    let c = cursor.get(len) || 0;
    while (c < list.length && list[c] < after) c += 1;
    cursor.set(len, c);
    return c < list.length ? list[c] : -1;
  };
  const isSpace = (c) => c === undefined || MD_SPACE.test(c);
  const isPunct = (c) => c !== undefined && MD_PUNCT.test(c);

  const n = text.length;
  let plain = 0;
  let i = 0;
  while (i < n) {
    const c = text[i];
    if (c === '!' ? text[i + 1] !== '[' : !'\\`*_[]<&'.includes(c)) {
      i += 1;
      continue;
    }
    if (i > plain) add(text.slice(plain, i));
    if (c === '\\') {
      const next = text[i + 1];
      if (next !== undefined && (MD_ESCAPABLE.includes(next) || next === '\n')) {
        add(next);
        i += 2;
      } else {
        add('\\');
        i += 1;
      }
    } else if (c === '`') {
      let e = i;
      while (text[e] === '`') e += 1;
      const len = e - i;
      const close = closerOf(len, e);
      if (close < 0) {
        add(text.slice(i, e));
        i = e;
      } else {
        let code = text.slice(e, close).replace(/\n/g, ' ');
        if (code.length > 1 && code[0] === ' ' && code[code.length - 1] === ' ' && code.trim() !== '') {
          code = code.slice(1, -1);
        }
        add({ tag: 'code', kids: [code] });
        i = close + len;
      }
    } else if (c === '&') {
      const e = mdEntity(text, i);
      add(e ? e.value : '&');
      i = e ? e.end : i + 1;
    } else if (c === '<') {
      MD_NAME.lastIndex = i;
      const name = MD_NAME.exec(text);
      MD_AUTOLINK.lastIndex = i;
      const auto = name ? null : MD_AUTOLINK.exec(text);
      if (name) {
        add(name[0]);
        i += name[0].length;
      } else if (auto) {
        const href = safeHref(auto[1]);
        if (href) addLink(href, [auto[1]]);
        else add(auto[0]);
        i += auto[0].length;
      } else {
        add('<');
        i += 1;
      }
    } else if (c === '*' || c === '_') {
      let e = i;
      while (text[e] === c) e += 1;
      const len = e - i;
      if (len > 3) {
        add(text.slice(i, e));
        i = e;
      } else {
        // CommonMark's flanking rules; `_` never opens or closes inside
        // a word.
        const prev = text[i - 1];
        const next = text[e];
        const left = !isSpace(next) && (!isPunct(next) || isSpace(prev) || isPunct(prev));
        const right = !isSpace(prev) && (!isPunct(prev) || isSpace(next) || isPunct(next));
        const canOpen = c === '*' ? left : left && (!right || isPunct(prev));
        const canClose = c === '*' ? right : right && (!left || isPunct(next));
        let rest = len;
        while (canClose && rest > 0) {
          let k = stack.length - 1;
          while (k >= 0 && !stack[k].link && stack[k].ch !== c) k -= 1;
          if (k < 0 || stack[k].link) break;
          while (stack.length - 1 > k) pour();
          const frame = stack[k];
          const use = frame.len >= 2 && rest >= 2 ? 2 : 1;
          const node = { tag: use === 2 ? 'strong' : 'em', kids: frame.kids };
          frame.len -= use;
          rest -= use;
          if (frame.len === 0) {
            stack.pop();
            add(node);
          } else {
            frame.kids = [node];
          }
        }
        if (rest > 0 && canOpen && stack.length < MD_DEPTH) stack.push({ ch: c, len: rest, kids: [] });
        else add(c.repeat(rest));
        i = e;
      }
    } else if (c === '[' || c === '!') {
      const open = c === '!' ? '![' : '[';
      if (stack.length < MD_DEPTH) stack.push({ link: true, image: c === '!', open, at: i, kids: [] });
      else add(open);
      i += open.length;
    } else {
      // `]`
      let k = stack.length - 1;
      while (k >= 0 && !stack[k].link) k -= 1;
      const frame = k >= 0 ? stack[k] : null;
      const tail = frame && !frame.dead && text[i + 1] === '(' ? mdLinkTail(text, i + 2) : null;
      if (!tail) {
        if (frame) while (stack.length > k) pour();
        add(']');
        i += 1;
      } else {
        while (stack.length - 1 > k) pour();
        stack.pop();
        const href = frame.image ? null : safeHref(tail.dest);
        if (href) {
          addLink(href, frame.kids);
        } else {
          // An image, or an address that may not be a link, shows its
          // source.
          add(text.slice(frame.at, tail.end));
        }
        i = tail.end;
      }
    }
    plain = i;
  }
  if (n > plain) add(text.slice(plain));
  while (stack.length) pour();
  return root.kids;
}

const mdBlank = (line) => line.trim() === '';

/**
 * The column the leading spaces and tabs of `s` reach when `s` starts at
 * column `col`, a tab reaching the next multiple of four.
 */
function mdIndent(s, col = 0) {
  let end = col;
  for (let i = 0; s[i] === ' ' || s[i] === '\t'; i += 1) end += s[i] === '\t' ? 4 - (end % 4) : 1;
  return end;
}

/**
 * The text after a container's marker, which starts at column `col`,
 * with its leading tabs written as the spaces they span there.
 */
function mdUntab(s, col) {
  return ' '.repeat(mdIndent(s, col) - col) + s.replace(/^[ \t]+/, '');
}

/**
 * `line` less `cols` columns of its indent, a tab cut through leaving
 * spaces. The tabs after those columns stay, so code keeps them.
 */
function mdStrip(line, cols) {
  let i = 0;
  let col = 0;
  while (col < cols && (line[i] === ' ' || line[i] === '\t')) {
    col += line[i] === '\t' ? 4 - (col % 4) : 1;
    i += 1;
  }
  return ' '.repeat(Math.max(0, col - cols)) + line.slice(i);
}

function mdFence(s) {
  const c = s[0];
  if (c !== '`' && c !== '~') return null;
  let k = 0;
  while (s[k] === c) k += 1;
  if (k < 3 || (c === '`' && s.indexOf('`', k) >= 0)) return null;
  return { ch: c, len: k };
}

function mdFenceCloses(line, fence) {
  const at = mdIndent(line);
  if (at >= 4) return false;
  let k = at;
  while (line[k] === fence.ch) k += 1;
  return k - at >= fence.len && line.slice(k).trim() === '';
}

/** The level of the ATX heading `s` opens, or 0 when it opens none. */
function mdHeadingLevel(s) {
  let level = 0;
  while (s[level] === '#') level += 1;
  if (level > 6 || (level < s.length && s[level] !== ' ' && s[level] !== '\t')) return 0;
  return level;
}

function mdHeading(s) {
  const level = mdHeadingLevel(s);
  if (!level) return null;
  let content = s.slice(level).trim();
  let j = content.length;
  while (j > 0 && content[j - 1] === '#') j -= 1;
  if (j === 0) content = '';
  else if (j < content.length && (content[j - 1] === ' ' || content[j - 1] === '\t')) content = content.slice(0, j).trimEnd();
  return { tag: MD_HEADINGS[level - 1], kids: mdInline(content) };
}

function mdBreak(s) {
  const c = s[0];
  if (c !== '-' && c !== '*' && c !== '_') return false;
  let count = 0;
  for (let i = 0; i < s.length; i += 1) {
    if (s[i] === c) count += 1;
    else if (s[i] !== ' ' && s[i] !== '\t') return false;
  }
  return count >= 3;
}

/**
 * A list item's marker at `indent`: whether ordered, its character or
 * delimiter, its number, its first line's content, and the column that
 * content starts at (W+N: marker width plus the columns of space after
 * it, one when there are five or more, so the content is then indented
 * code).
 */
function mdMarker(line, indent) {
  let i = indent;
  const c = line[i];
  let ordered = false;
  let start = null;
  let ch = c;
  if (c === '-' || c === '+' || c === '*') i += 1;
  else {
    let j = i;
    while (j - i < 9 && line[j] >= '0' && line[j] <= '9') j += 1;
    if (j === i || (line[j] !== '.' && line[j] !== ')')) return null;
    ordered = true;
    start = Number(line.slice(i, j));
    ch = line[j];
    i = j + 1;
  }
  const rest = mdUntab(line.slice(i), i);
  if (rest && rest[0] !== ' ') return null;
  let k = 0;
  while (rest[k] === ' ') k += 1;
  const empty = k >= rest.length;
  const gap = empty || k > 4 ? 1 : k;
  return { ordered, ch, start, text: rest.slice(gap), at: i + gap, empty };
}

/** A table's cells: `\|` is a pipe, an outer pipe is dropped, and cells past `max` are not read. */
function mdCells(line, max = Infinity) {
  let s = line.trim();
  if (s[0] === '|') s = s.slice(1);
  if (s.endsWith('|') && !s.endsWith('\\|')) s = s.slice(0, -1);
  const cells = [];
  let cell = '';
  let from = 0;
  for (let k = 0; k < s.length && cells.length < max; k += 1) {
    if (s[k] === '\\' && s[k + 1] === '|') {
      cell += `${s.slice(from, k)}|`;
      k += 1;
      from = k + 1;
    } else if (s[k] === '|') {
      cells.push((cell + s.slice(from, k)).trim());
      cell = '';
      from = k + 1;
    }
  }
  if (cells.length < max) cells.push((cell + s.slice(from)).trim());
  return cells;
}

/** The alignment of each column of a delimiter row, or null when `line` is not one. */
function mdDelimiterRow(line) {
  if (!line.includes('|') || !line.includes('-')) return null;
  for (let k = 0; k < line.length; k += 1) {
    if (!'|:- \t'.includes(line[k])) return null;
  }
  const aligns = [];
  for (const cell of mdCells(line)) {
    if (!/^:?-+:?$/.test(cell)) return null;
    const l = cell[0] === ':';
    const r = cell[cell.length - 1] === ':';
    aligns.push(r ? (l ? 'center' : 'right') : null);
  }
  return aligns;
}

/**
 * A GFM table from `lines[i]` (the header) on, or null. A short row is
 * not padded: it gets only the cells it has, so every cell drawn is
 * paid for by text.
 */
function mdTable(lines, i, depth) {
  const head = lines[i];
  if (!head.includes('|')) return null;
  const aligns = mdDelimiterRow(lines[i + 1]);
  if (!aligns) return null;
  const titles = mdCells(head);
  if (titles.length !== aligns.length) return null;
  const row = (cells, tag) => {
    const tr = { tag: 'tr', kids: [] };
    cells.forEach((text, k) => {
      tr.kids.push({ tag, cls: MD_ALIGN[aligns[k]], kids: mdInline(text) });
    });
    return tr;
  };
  const table = { tag: 'table', kids: [{ tag: 'thead', kids: [row(titles, 'th')] }] };
  const body = { tag: 'tbody', kids: [] };
  let j = i + 2;
  while (j < lines.length && !mdBlank(lines[j]) && !mdStarts(lines[j], depth)) {
    body.kids.push(row(mdCells(lines[j], aligns.length), 'td'));
    j += 1;
  }
  if (body.kids.length) table.kids.push(body);
  return { node: { tag: 'div', cls: 'table-scroll', kids: [table] }, next: j };
}

/** Whether `line` starts a block that ends a table. */
function mdStarts(line, depth) {
  const indent = mdIndent(line);
  if (indent >= 4) return false;
  const s = line.slice(indent);
  if (mdFence(s) || mdHeadingLevel(s) || mdBreak(s)) return true;
  if (depth >= MD_DEPTH) return false;
  return s[0] === '>' || mdMarker(line, indent) !== null;
}

function mdCode(lines) {
  return { tag: 'pre', kids: [{ tag: 'code', kids: [lines.join('\n')] }] };
}

/** A list from `lines[i]` on into `out`; the index after it. */
function mdList(lines, i, depth, out) {
  const first = mdMarker(lines[i], mdIndent(lines[i]));
  const list = { tag: first.ordered ? 'ol' : 'ul', kids: [] };
  if (first.ordered && first.start !== 1) list.start = first.start;
  out.push(list);
  let j = i;
  for (;;) {
    let b = j;
    while (b < lines.length && mdBlank(lines[b])) b += 1;
    if (b >= lines.length) return j;
    const line = lines[b];
    const indent = mdIndent(line);
    if (indent >= 4 || mdBreak(line.slice(indent))) return j;
    const m = mdMarker(line, indent);
    if (!m || m.ordered !== first.ordered || m.ch !== first.ch) return j;
    const item = [m.empty ? '' : m.text];
    let k = b + 1;
    while (k < lines.length) {
      const l = lines[k];
      if (mdBlank(l)) item.push('');
      else if (mdIndent(l) >= m.at) item.push(mdStrip(l, m.at));
      else break;
      k += 1;
    }
    while (item.length > 1 && item[item.length - 1] === '') {
      item.pop();
      k -= 1;
    }
    list.kids.push({ tag: 'li', kids: mdBlocks(item, depth + 1) });
    j = k;
  }
}

/** The blocks of `lines`, a container `depth` levels down. */
function mdBlocks(lines, depth) {
  const out = [];
  let para = null;
  const flush = () => {
    if (para) out.push({ tag: 'p', kids: mdInline(para.join('\n')) });
    para = null;
  };
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (mdBlank(line)) {
      flush();
      i += 1;
      continue;
    }
    const indent = mdIndent(line);
    if (indent >= 4) {
      if (para) {
        para.push(line.trim());
        i += 1;
        continue;
      }
      const code = [];
      let j = i;
      while (j < lines.length && (mdBlank(lines[j]) || mdIndent(lines[j]) >= 4)) {
        code.push(mdStrip(lines[j], 4));
        j += 1;
      }
      while (code.length && code[code.length - 1].trim() === '') {
        code.pop();
        j -= 1;
      }
      out.push(mdCode(code));
      i = j;
      continue;
    }
    const s = line.slice(indent);
    const fence = mdFence(s);
    if (fence) {
      // Unclosed, it runs to the end of its container.
      flush();
      const code = [];
      let j = i + 1;
      while (j < lines.length && !mdFenceCloses(lines[j], fence)) {
        code.push(mdStrip(lines[j], indent));
        j += 1;
      }
      out.push(mdCode(code));
      i = j + 1;
      continue;
    }
    const heading = mdHeading(s);
    if (heading) {
      flush();
      out.push(heading);
      i += 1;
      continue;
    }
    if (mdBreak(s)) {
      flush();
      out.push({ tag: 'hr', kids: [] });
      i += 1;
      continue;
    }
    if (depth < MD_DEPTH && s[0] === '>') {
      flush();
      const quoted = [];
      let j = i;
      while (j < lines.length) {
        const l = lines[j];
        const at = mdIndent(l);
        if (at >= 4 || l[at] !== '>') break;
        const rest = mdUntab(l.slice(at + 1), at + 1);
        quoted.push(rest[0] === ' ' ? rest.slice(1) : rest);
        j += 1;
      }
      out.push({ tag: 'blockquote', kids: mdBlocks(quoted, depth + 1) });
      i = j;
      continue;
    }
    // A paragraph is interrupted only by an item with content, an
    // ordered one only when numbered 1.
    const marker = depth < MD_DEPTH ? mdMarker(line, indent) : null;
    if (marker && (!para || (!marker.empty && (!marker.ordered || marker.start === 1)))) {
      flush();
      i = mdList(lines, i, depth, out);
      continue;
    }
    if (i + 1 < lines.length && s.includes('|')) {
      const table = mdTable(lines, i, depth);
      if (table) {
        flush();
        out.push(table.node);
        i = table.next;
        continue;
      }
    }
    if (!para) para = [];
    para.push(s.trimEnd());
    i += 1;
  }
  flush();
  return out;
}

/**
 * Markdown read into plain objects, `{ tag, kids, href, start, cls }`
 * and strings, every tag one of `MD_TAGS`. What it reads: ATX headings,
 * paragraphs, fenced and indented code, block quotes, bullet and
 * ordered lists, thematic breaks, GFM tables, and inline escapes,
 * entities, code spans, emphasis, links and `<http…>` autolinks. Raw
 * HTML is text; an image shows its source. A single newline in a
 * paragraph stays a line break.
 */
function parseMarkdown(text) {
  const lines = String(text).split('\n').map((l) => (l.endsWith('\r') ? l.slice(0, -1) : l));
  return mdBlocks(lines, 0);
}

function mdElement(doc, node) {
  if (typeof node === 'string') return doc.createTextNode(node);
  if (!MD_TAGS.has(node.tag)) throw new Error(`no element ${node.tag}`);
  const el = doc.createElement(node.tag);
  if (node.cls) el.className = node.cls;
  if (node.tag === 'a') {
    const href = safeHref(node.href);
    if (!href) throw new Error('a link that may not be one');
    el.href = href;
    el.target = '_blank';
    el.rel = 'noopener noreferrer';
  }
  if (node.tag === 'ol' && node.start != null) el.start = node.start;
  for (const kid of node.kids || []) {
    if (kid !== '') el.append(mdElement(doc, kid));
  }
  return el;
}

/**
 * Draws `text` as Markdown in `holder` with `doc`'s elements and text
 * nodes only. Anything that throws, in the reader or here, leaves the
 * whole text in `holder` as plain text instead.
 */
function renderAnswer(doc, holder, text, parse = parseMarkdown) {
  try {
    const made = [];
    for (const node of parse(text)) made.push(mdElement(doc, node));
    holder.textContent = '';
    for (const el of made) holder.append(el);
    holder.className = 'answer';
  } catch (_) {
    holder.textContent = text;
    holder.className = 'answer plain';
  }
}

// --- a standing agent's items board, under the reply box

// Which agents' boards this browser keeps unfolded.
const ITEMS_OPEN_KEY = 'switchboard-items-open';
// What an "other" chosen on a card is staged as; never an option word,
// since it has a space.
const OWN_CHOICE = 'own words';
// The longest answer in the owner's own words the host keeps.
const OWN_MAX = 1000;
const OPEN_ITEM_STATES = ['needs_answer', 'owner_todo', 'waiting'];
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

/**
 * The name a standing agent's items are kept under, or null for any
 * other session. The wire carries no flag; as the headset reads it, a
 * standing agent runs in `<data dir>/standing/<name>` and no other
 * session does.
 */
function standingName(session) {
  if (!session || (session.kind !== 'claude' && session.kind !== 'codex')) return null;
  const parts = String(session.cwd || '').split('/').filter(Boolean);
  if (parts.length < 2 || parts[parts.length - 2] !== 'standing') return null;
  return parts[parts.length - 1].toLowerCase();
}

/** Whether an item waits on a Dispatch ticket whose wait fired. */
function ticketFired(item) {
  const ticket = item.waits_on && item.waits_on.ticket;
  return item.state === 'waiting' && Boolean(ticket && ticket.fired);
}

/**
 * The items as the Mac's board groups them: open items only; Answered
 * holds an answered item and a fired ticket wait; Waiting the due ones
 * first, then by due time with none first; Needs you the rest in the
 * host's order. `doneToday` counts the closes since `dayStart`, and
 * `closedEarlier` says whether any was before it: the host leaves the
 * oldest closed out of a long reply, so then none left out is today's.
 */
function itemBoard(items, dayStart) {
  const board = { needsYou: [], answered: [], waiting: [], doneToday: 0, closedEarlier: false };
  for (const item of items || []) {
    if (!OPEN_ITEM_STATES.includes(item.state)) {
      if (item.closed_ms != null && item.closed_ms >= dayStart) board.doneToday += 1;
      else if (item.closed_ms != null) board.closedEarlier = true;
    } else if (item.answer || ticketFired(item)) {
      board.answered.push(item);
    } else if (item.state === 'waiting') {
      board.waiting.push(item);
    } else {
      board.needsYou.push(item);
    }
  }
  const dueAt = (item) => (item.waits_on && item.waits_on.due_ms != null ? item.waits_on.due_ms : -1);
  board.waiting.sort((a, b) => (Number(Boolean(b.due)) - Number(Boolean(a.due))) || (dueAt(a) - dueAt(b)));
  return board;
}

/**
 * The line under the board: the closes of today, and how many closed
 * items the host left out of the reply. `3+` when some of those may be
 * today's too.
 */
function doneLine(board, leftOut) {
  if (!leftOut) return `Done today ${board.doneToday}`;
  return `Done today ${board.doneToday}${board.closedEarlier ? '' : '+'} · ${leftOut} closed left out`;
}

/** The words an item is answered with: its options, and `done` for a to-do. */
function itemWords(item) {
  const words = (item.options || []).map((o) => ({ word: o.word, consequence: o.consequence || '', recommended: Boolean(o.recommended) }));
  if (item.state === 'owner_todo') words.push({ word: 'done', consequence: 'tell the agent you did it', recommended: false });
  return words;
}

/** Whether a card offers "other": an open question with options, none of them `other`. */
function offersOther(item) {
  const options = item.options || [];
  return item.state === 'needs_answer' && !item.answer && options.length > 0
    && !options.some((o) => o.word === 'other');
}

/** An own-words answer as the host keeps it: its runs of white space folded to one. */
function ownText(text) {
  return String(text || '').split(/\s+/).filter(Boolean).join(' ');
}

/**
 * What Send carries, as the Mac's `staged_answers` reads its card: the
 * staged answers in row order, `{key, word}`, and the own-words answers
 * with text, `{key, text}`. `staged` maps a key to a word or
 * `OWN_CHOICE`, `own` a key to its text. The maps returned keep every
 * choice but those whose row left Needs you or whose word is gone; an
 * "other" with no text yet stays chosen and is not counted.
 */
function stagedSend(board, staged, own) {
  const send = { answers: [], own: [] };
  const keptStaged = new Map();
  const keptOwn = new Map();
  for (const item of board.needsYou) {
    const word = staged.get(item.key);
    if (word == null) continue;
    if (word === OWN_CHOICE) {
      if (!offersOther(item)) continue;
      keptStaged.set(item.key, word);
      if (own.has(item.key)) keptOwn.set(item.key, own.get(item.key));
      const text = ownText(own.get(item.key));
      if (text) send.own.push({ key: item.key, text });
    } else if (itemWords(item).some((w) => w.word === word)) {
      keptStaged.set(item.key, word);
      send.answers.push({ key: item.key, word });
    }
  }
  return { send, staged: keptStaged, own: keptOwn };
}

/** The board's fold line: how many items need the owner. */
function itemsHeader(board) {
  const n = board.needsYou.length;
  if (n === 0) return 'Items: nothing needs you';
  return n === 1 ? 'Items: 1 needs you' : `Items: ${n} need you`;
}

/** Send's label for `n` answers. */
function sendLabel(n) {
  return n === 1 ? 'Send 1 answer' : `Send ${n} answers`;
}

/**
 * Why nothing can be typed into the agent now, as far as the page can
 * tell from its session, or null; the host checks the rest.
 */
function itemGate(session) {
  if (!session) return 'not running';
  if (session.kind === 'codex') return 'Codex takes typed answers only';
  if (session.liveness !== 'running') return 'not running';
  if (session.trust_question) return 'at a prompt';
  return null;
}

/** A time as the Mac's board shows it, `Dec 14 09:05`, in local time. */
function itemTime(ms) {
  const d = new Date(ms);
  const two = (n) => String(n).padStart(2, '0');
  return `${MONTHS[d.getMonth()]} ${d.getDate()} ${two(d.getHours())}:${two(d.getMinutes())}`;
}

/**
 * A waiting item's line, as the Mac's board words it: `until …`,
 * `on ticket …` and `on <event> (a note; does not fire)`, joined by
 * "or".
 */
function waitLine(item) {
  const w = item.waits_on || {};
  const on = [];
  if (w.due_ms != null) on.push(`until ${itemTime(w.due_ms)}`);
  const t = w.ticket;
  // A due time that fired ended the ticket wait too.
  if (t && !t.fired && w.due_fired_ms == null) on.push(t.host ? `on ticket ${t.ticket} on ${t.host} (${t.what})` : `on ticket ${t.ticket} (${t.what})`);
  if (w.event) on.push(`on ${w.event} (a note; does not fire)`);
  return on.join(' or ');
}

/** What became of a fired ticket wait's line. */
function firedDelivery(item, codex) {
  if (codex) return 'not delivered to Codex';
  return item.waits_on.ticket.sent_ms == null ? 'waits to reach the agent' : 'sent, not yet carried out';
}

/** The agents whose boards are unfolded, from what was stored. */
function readItemsOpen(raw) {
  return Array.isArray(raw) ? raw.filter((n) => typeof n === 'string') : [];
}

if (typeof module !== 'undefined' && module.exports) {
  module.exports = {
    API,
    parseFragment,
    deviceName,
    inferUnauthorized,
    isCurrent,
    DEFAULT_VIEW,
    readView,
    isLive,
    recencyMs,
    silentLine,
    arrangeSessions,
    emptyText,
    changedCount,
    sinceText,
    route,
    hasRuns,
    defaultRun,
    durationText,
    runRow,
    needsOutput,
    conversationQuery,
    mergeTurns,
    entryMark,
    conversationRead,
    turnBoundary,
    earlierBefore,
    afterSend,
    pinGroups,
    ticketsOnly,
    nextDelay,
    listGap,
    spaced,
    frameWants,
    holdMs,
    nextHold,
    backOff,
    ticketsStale,
    ticketGroups,
    pendingDecisions,
    decisionFiles,
    ticketsNotice,
    parseMarkdown,
    safeHref,
    renderAnswer,
    OWN_CHOICE,
    OWN_MAX,
    standingName,
    itemBoard,
    doneLine,
    itemWords,
    offersOther,
    ownText,
    stagedSend,
    itemsHeader,
    sendLabel,
    itemGate,
    itemTime,
    waitLine,
    firedDelivery,
    readItemsOpen,
  };
}

// --- the page

if (typeof document !== 'undefined') {
  const $ = (id) => document.getElementById(id);
  const state = {
    me: null,
    listMark: null,
    open: null,
    // Which opening of a session this is, moved on by each open and each
    // close, so a read for one that ended is told apart from a read for
    // the same session opened again.
    opening: 0,
    sessions: {},
    // The last list loaded, which the list's controls arrange without
    // asking the host again.
    loaded: { projects: [], sessionsByProject: {} },
    view: readView(null),
    search: '',
    projectChoices: null,
    held: {},
    // The open conversation's turns, kept in memory only.
    turns: [],
    resumeId: null,
    // The `entryMark` of the entry the drawn conversation was read
    // against, null when unknown, which makes the next refresh read.
    readMark: null,
    codexTerminal: false,
    // The timer of a pending confirming re-read after a turn's boundary.
    confirm: null,
    scrollToEnd: false,
    // The run the reader chose of the open command or service (null
    // follows the newest), and the `{n, ended_ms}` of the output drawn.
    run: null,
    runRead: null,
    pending: null,
    chain: Promise.resolve(),
    // What a whole list reload takes, by the last listing of projects.
    listRequests: 0,
    // What to run again once a hold is over while no device is known.
    retry: null,
    socket: null,
    socketRetry: SOCKET_RETRY_MS,
    pollMs: POLL_FAST_MS,
    timer: null,
    // The pins section: whether a walk has drawn it, and the `listMark`
    // the last walk filtered its pins by, null after a walk that got no
    // answer.
    pinsDrawn: false,
    pinsMark: null,
    // A poll asked for a list reload, which the pins are walked after.
    pinsDue: false,
    // When the last poll began, whether one is in flight, and whether a
    // frame asked for the next one sooner (`nextDelay`).
    polledAt: null,
    polling: false,
    hinted: false,
    // `sessions`, `tickets` or `pins`, the header's choice; not kept
    // across loads.
    section: 'sessions',
    // The open ticket's id, the last listing drawn, the `/waiting` mark
    // the tickets drawn were read at with the ticket open then, and the
    // keys of what is drawn, so an unchanged reply redraws nothing.
    ticket: null,
    listing: null,
    ticketsHeld: null,
    drawnIndex: null,
    drawnTicket: null,
  };

  class HttpError extends Error {
    constructor(status, code, message) {
      super(message || code);
      this.status = status;
      this.code = code;
    }
  }

  const clock = () => performance.now();
  const later = (work, ms) => setTimeout(work, ms);

  const SLOW_TEXT = 'The host asked this page to slow down.';

  const hold = backOff(clock, later, {
    resume: () => resume(),
    changed: (slowed) => { $('slow').hidden = !slowed; },
  });

  const listReads = spaced(() => listGap(state.listRequests), () => serial(readList), clock, later);
  const sessionReads = spaced(() => SESSION_GAP_MS, () => serial(readSession), clock, later);

  const hidden = () => document.visibilityState !== 'visible';

  /**
   * Whether what moves now is read later: by the poll that shows a
   * hidden tab, or by `resume` when a hold is over. A run refused here
   * would only put off the one that can go through.
   */
  const readsLater = () => hidden() || hold.closed();

  function askList() {
    if (!readsLater()) listReads.ask();
  }

  /** Whether a request was refused, or not sent, because the host said to slow down. */
  function toldToWait(error) {
    return error instanceof HttpError && error.status === 429;
  }

  /**
   * One request. After a 429 none is sent until the hold is over: each
   * is refused here as the host would. `/info` and `/pair` are apart, as
   * their limits are on the host.
   */
  async function call(entry, id, body, query, n) {
    const held = entry !== API.info && entry !== API.pair;
    if (held && hold.closed()) throw new HttpError(429, 'rate_limited', SLOW_TEXT);
    const turn = hold.turn();
    const { method, path } = route(entry, id, n);
    const init = { method, credentials: 'same-origin', cache: 'no-store', headers: {} };
    if (body !== undefined) {
      init.headers['Content-Type'] = 'application/json';
      init.body = JSON.stringify(body);
    }
    const response = await fetch(path + (query || ''), init);
    if (held && response.status === 429) {
      hold.refused(turn, response.headers.get('Retry-After'));
      throw new HttpError(429, 'rate_limited', SLOW_TEXT);
    }
    let json = null;
    try { json = await response.json(); } catch (_) { json = null; }
    if (!response.ok) {
      const error = (json && json.error) || {};
      throw new HttpError(response.status, error.code || 'failed', error.message);
    }
    return json;
  }

  function stored() {
    try { return JSON.parse(localStorage.getItem(STORE_KEY)); } catch (_) { return null; }
  }

  /**
   * The list's choices this browser kept. Storage may be refused or
   * cleared, so the defaults are always a whole answer.
   */
  function storedView() {
    try { return readView(JSON.parse(localStorage.getItem(VIEW_KEY))); } catch (_) { return readView(null); }
  }

  function saveView() {
    try { localStorage.setItem(VIEW_KEY, JSON.stringify(state.view)); } catch (_) { /* kept for this visit only */ }
  }

  function show(section) {
    for (const id of ['notice', 'list', 'session', 'pins', 'tickets']) $(id).hidden = id !== section;
    $('header').hidden = section === 'notice' || !state.me;
  }

  function notice(title, text) {
    $('notice-title').textContent = title;
    $('notice-text').textContent = text;
    show('notice');
  }

  const NOTICES = {
    unpaired: ['Not paired', 'Open Remote devices on the Mac, allow pairing, and scan its code with this phone.'],
    removed: ['This device was removed on the host', 'Pair again from the Mac’s Remote devices window.'],
    changed: ['Identity changed', 'The host at this address is not the one this browser paired with. Pair again.'],
    unreachable: ['Can’t reach the host', 'Check that the Mac is awake, Switchboard is running, and it allows devices on the local network.'],
    cookieRefused: ['Paired, but this browser did not keep the sign-in', 'The Mac lists this device; remove it there. This browser refused the host’s cookie, so try another browser.'],
  };

  const PAIR_ERRORS = {
    pairing_closed: 'Pairing is not open on the Mac. Open it again and scan the new code.',
    wrong_code: 'The code did not match. Scan the code the Mac shows now.',
    wrong_key: 'The host refused the key. Scan the code again on the Mac you mean.',
    rate_limited: 'Too many attempts. Wait a minute and scan again.',
  };

  async function unauthorized() {
    stopUpdates();
    const saved = stored();
    let info = null;
    if (saved) {
      try { info = (await call(API.info)).body; } catch (_) { info = null; }
    }
    const [title, text] = NOTICES[inferUnauthorized(saved, info)];
    state.me = null;
    state.retry = null;
    hold.ended(hold.turn());
    notice(title, text);
  }

  /**
   * A failed request: a 401 says why; no answer says so until a later
   * poll succeeds; any other error says so only before the list was
   * ever drawn, since otherwise the page would be left blank. One to
   * slow down is tried again without the reader.
   */
  async function failed(error) {
    if (error instanceof HttpError && error.status === 401) return unauthorized();
    if (!(error instanceof HttpError)) return notice(...NOTICES.unreachable);
    if (toldToWait(error)) return state.listMark ? null : notice('Waiting for the host', `${SLOW_TEXT} The sessions show here as soon as it answers.`);
    if (!state.listMark) return notice('The host answered with an error', `${error.message}. Reload to try again.`);
    return null;
  }

  /**
   * Run `work` after every request queued before it: one at a time,
   * since requests in parallel would open new connections and the host
   * holds three from one address that have not yet authenticated before
   * it refuses a fourth. After pairing the calls ride one kept
   * connection; before, the host closes after each reply, so each is
   * its own. Work already in the queue calls the inner functions
   * directly, never `serial` again.
   */
  function serial(work) {
    const run = state.chain.then(() => work());
    state.chain = run.catch(() => null);
    return run;
  }

  /**
   * The section the signed-in page is on: the tickets, the pins, the
   * open session or the list. A late list draw lands here too, so it
   * cannot take the reader out of the tickets or the pins.
   */
  function showCurrent() {
    if (state.section === 'tickets') show('tickets');
    else if (state.section === 'pins') show('pins');
    else show(state.open ? 'session' : 'list');
  }

  async function pair(invite) {
    let info;
    try { info = (await call(API.info)).body; } catch (_) { return notice(...NOTICES.unreachable); }
    if (String(info.spki_sha256).toLowerCase() !== invite.key || String(info.server_id).toLowerCase() !== invite.id) {
      return notice('Wrong host', 'This address is a different Switchboard than the code was for. Nothing was sent.');
    }
    try {
      await call(API.pair, null, {
        code: invite.code,
        spki_sha256: invite.key,
        device_name: deviceName(navigator.userAgent, navigator.maxTouchPoints || 0),
        transport: 'cookie',
      });
    } catch (error) {
      if (error instanceof HttpError) return notice('Pairing failed', PAIR_ERRORS[error.code] || error.message);
      return notice(...NOTICES.unreachable);
    }
    return confirmPairing(invite, info);
  }

  /**
   * The host is remembered only once the cookie is shown to work: a
   * browser that refused it would otherwise read its next 401 as this
   * device removed on the host. The code is spent by now, so after a
   * hold it is this that runs again and not `pair`.
   */
  async function confirmPairing(invite, info) {
    state.retry = () => confirmPairing(invite, info);
    try {
      state.me = (await call(API.me)).body;
    } catch (error) {
      if (error instanceof HttpError && error.status === 401) return notice(...NOTICES.cookieRefused);
      return failed(error);
    }
    localStorage.setItem(STORE_KEY, JSON.stringify({
      server_id: invite.id,
      spki_sha256: invite.key,
      server_name: info.server_name,
    }));
    return enter();
  }

  async function start() {
    state.retry = start;
    try {
      state.me = (await call(API.me)).body;
    } catch (error) {
      return failed(error);
    }
    return enter();
  }

  /** Draw the signed-in page for `state.me` and keep it current. */
  async function enter() {
    $('host-name').textContent = state.me.server_name || 'Switchboard';
    $('scope').textContent = state.me.scope;
    await listReads.atOnce();
    startUpdates();
    return null;
  }

  /**
   * The hold is over: what it kept from being read is asked for, or the
   * sign-in it stopped is tried again. A hidden tab leaves it to the
   * poll that shows it.
   */
  function resume() {
    if (!state.me) return state.retry && state.retry();
    if (hidden()) return null;
    if (state.section === 'tickets') return poll();
    state.pinsMark = null;
    state.pinsDue = true;
    listReads.ask();
    if (state.open) sessionReads.ask();
    return null;
  }

  /**
   * One list reload, in the queue, then the pins when a poll asked. The
   * Tickets section reads no list; its poll sees what moved meanwhile
   * once the reader is back.
   */
  async function readList() {
    if (state.section === 'tickets') return null;
    if (!(await loadList()) || !state.pinsDue) return null;
    state.pinsDue = false;
    if (state.me && !sameMark(state.pinsMark, state.listMark)) await loadPins();
    return null;
  }

  /** Reads and draws the list, then the open session; true when the whole of it was read. */
  async function loadList() {
    const turn = hold.turn();
    let projects;
    const sessionsByProject = {};
    let mark;
    try {
      const reply = await call(API.projects);
      mark = { epoch: reply.epoch, revision: reply.revision };
      projects = reply.body.projects || [];
      state.listRequests = 1 + projects.length;
      for (const p of projects) {
        const r = await call(API.sessions, p.id);
        sessionsByProject[p.id] = r.body.sessions || [];
      }
    } catch (error) {
      await failed(error);
      return false;
    }
    hold.ended(turn);
    if (!isCurrent(state.listMark, mark)) return true;
    state.listMark = mark;
    state.sessions = {};
    for (const list of Object.values(sessionsByProject)) {
      for (const s of list) state.sessions[s.id] = s;
    }
    state.loaded = { projects, sessionsByProject };
    drawProjectChoices();
    redraw();
    if (state.open) {
      if (state.sessions[state.open]) await loadSession();
      else closeSession();
    }
    return true;
  }

  /**
   * The open session's entry read alone, then what it shows: what a
   * frame about it asks for, so it stays current between list reloads.
   * One the host no longer has is left to the list, which closes it.
   */
  async function readSession() {
    const id = state.open;
    if (!id) return null;
    try {
      const reply = await call(API.session, id);
      if (state.open !== id) return null;
      state.sessions[id] = reply.body.session;
    } catch (error) {
      if (error instanceof HttpError && error.status === 404) return askList();
      return failed(error);
    }
    return loadSession();
  }

  /** The list arranged under the current choices, drawn. */
  function redraw() {
    const { projects, sessionsByProject } = state.loaded;
    drawList(arrangeSessions(projects, sessionsByProject, state.view, state.search));
  }

  /**
   * A checkbox per project, rebuilt only when the projects change, so a
   * poll does not take a tick from under the reader's finger.
   */
  function drawProjectChoices() {
    const projects = state.loaded.projects;
    const key = JSON.stringify(projects.map((p) => [p.id, p.name]));
    if (key !== state.projectChoices) {
      state.projectChoices = key;
      const root = $('f-project-list');
      root.replaceChildren();
      for (const project of projects) {
        const label = document.createElement('label');
        label.className = 'check';
        const box = document.createElement('input');
        box.type = 'checkbox';
        box.value = project.id;
        box.addEventListener('change', () => {
          state.view.projects = Array.from(root.querySelectorAll('input:checked'), (b) => b.value);
          viewChanged();
        });
        const name = document.createElement('span');
        name.textContent = project.name;
        label.append(box, name);
        root.append(label);
      }
    }
    syncControls();
  }

  /**
   * The controls showing `state.view`. The search box is left alone: it
   * is only ever what the reader typed, and setting it would move their
   * caret.
   */
  function syncControls() {
    $('f-state').value = state.view.state;
    $('f-kind').value = state.view.kind;
    $('f-sort').value = state.view.sort;
    const picked = new Set(state.view.projects);
    for (const box of $('f-project-list').querySelectorAll('input')) box.checked = picked.has(box.value);
    // The count keeps a folded band from narrowing the list unseen.
    const changed = changedCount(state.view, state.loaded.projects);
    $('filters-toggle').textContent = changed ? `Filters (${changed})` : 'Filters';
  }

  function viewChanged() {
    saveView();
    syncControls();
    redraw();
  }

  function showEverything() {
    state.view = { ...state.view, state: 'all', kind: 'all', projects: [] };
    state.search = '';
    $('search').value = '';
    viewChanged();
  }

  function toggleFilters() {
    const open = $('filters').hidden;
    $('filters').hidden = !open;
    $('filters-toggle').setAttribute('aria-expanded', String(open));
  }

  /** A session's kind, card and age, for its row and its page. */
  function metaText(s, now) {
    return [s.kind, s.card, sinceText(recencyMs(s) || null, now)].filter(Boolean).join(' · ');
  }

  /** The empty text, counts and hidden-waiting line above the rows. */
  function drawSummary(result) {
    $('list-empty').hidden = result.shown > 0;
    $('list-empty-text').textContent = emptyText(result, state.view, state.search);
    $('show-all').hidden = result.total === 0;
    $('list-count').textContent = `${result.shown} of ${result.total} shown`;
    const hidden = result.hiddenWaiting;
    $('list-hidden-waiting').hidden = hidden === 0;
    $('list-hidden-waiting').textContent = hidden === 1
      ? '1 session waiting on you is hidden by the filters'
      : `${hidden} sessions waiting on you are hidden by the filters`;
  }

  function drawList(result) {
    drawSummary(result);
    const root = $('sessions');
    root.replaceChildren();
    const now = Date.now();
    for (const { project, session: s } of result.rows) {
      const row = document.createElement('button');
      row.type = 'button';
      row.className = s.waiting ? 'row is-waiting' : 'row';
      if (s.waiting) {
        const w = document.createElement('p');
        w.className = 'waiting';
        w.textContent = s.waiting_reason ? `Waiting on you: ${s.waiting_reason}` : 'Waiting on you';
        row.append(w);
      }
      const name = document.createElement('div');
      name.className = 'name';
      name.textContent = s.name;
      const meta = document.createElement('div');
      meta.className = 'meta';
      meta.textContent = [project.name, metaText(s, now)].filter(Boolean).join(' · ');
      row.append(name, meta);
      row.addEventListener('click', () => openSession(s.id));
      root.append(row);
    }
    showCurrent();
  }

  function openSession(id) {
    if (state.open !== id) {
      state.opening += 1;
      $('reply-text').value = '';
      $('reply-status').textContent = '';
      $('session-text').textContent = '';
      state.pending = null;
      state.turns = [];
      state.resumeId = null;
      state.codexTerminal = false;
      $('codex-view').hidden = true;
      $('turn-list').replaceChildren();
      $('turns').hidden = true;
      $('earlier').hidden = true;
      // A read of the opening before may still hold it disabled.
      $('earlier').disabled = false;
      $('earlier-error').textContent = '';
      state.scrollToEnd = true;
      state.run = null;
      state.runRead = null;
      $('run-list').replaceChildren();
      $('runs-note').textContent = '';
      $('runs').hidden = true;
      clearConfirm();
      resetItems();
    }
    state.open = id;
    show('session');
    serial(loadSession);
  }

  /** A Back tapped at the end of a long view: what follows starts at its top. */
  function backToTop(close) {
    close();
    window.scrollTo(0, 0);
  }

  function closeSession() {
    state.open = null;
    state.opening += 1;
    $('runs').hidden = true;
    clearConfirm();
    showCurrent();
  }

  /**
   * Cancels the pending confirming read. The mark goes with it: a read
   * the confirmation was to correct must not be skipped as current when
   * the session is opened again.
   */
  function clearConfirm() {
    if (state.confirm) clearTimeout(state.confirm);
    state.confirm = null;
    state.readMark = null;
  }

  // Serialize a switch with reads already in flight. An idle conversation
  // must redraw even when the session entry has not changed since the switch.
  function switchCodexView(terminal) {
    const id = state.open;
    serial(() => {
      if (!id || state.open !== id || state.codexTerminal === terminal) return null;
      clearConfirm();
      state.codexTerminal = terminal;
      showText('Loading…');
      return loadSession();
    });
  }

  async function loadSession() {
    const id = state.open;
    const s = state.sessions[id];
    if (!s) return null;
    const canSwitch = s.kind === 'codex' && Boolean(s.resume_id);
    if (!canSwitch) state.codexTerminal = false;
    $('codex-view').hidden = !canSwitch;
    $('show-conversation').setAttribute('aria-pressed', String(!state.codexTerminal));
    $('show-terminal').setAttribute('aria-pressed', String(state.codexTerminal));
    $('session-name').textContent = s.name;
    $('session-meta').textContent = metaText(s, Date.now());
    $('session-waiting').hidden = !s.waiting;
    $('session-waiting').textContent = s.waiting_reason ? `Waiting on you: ${s.waiting_reason}` : 'Waiting on you';
    const canReply = state.me && state.me.scope === 'control';
    $('reply').hidden = !canReply || s.prompt_refusal != null;
    $('session-refusal').hidden = !canReply || s.prompt_refusal == null;
    $('session-refusal').textContent = s.prompt_refusal ? `No reply from here: ${s.prompt_refusal}` : '';
    // Before the conversation's early return: an answer recorded or a
    // wait fired moves the items and not this entry.
    await loadItems(id);
    if (state.open !== id) return null;
    const conversation = conversationRead(s, state.readMark, state.codexTerminal);
    if (conversation === 'keep') return null;
    if (conversation === 'read') return readLatest(id, s);
    if (hasRuns(s)) return loadRuns(id, s, {});
    $('runs').hidden = true;
    return readScreen(id);
  }

  /** The pane's screen, or the host's refusal, in the text block. */
  async function readScreen(id) {
    const key = `${API.screen} ${id}`;
    try {
      const reply = await call(API.screen, id);
      if (state.open !== id || !isCurrent(state.held[key], reply)) return null;
      state.held[key] = { epoch: reply.epoch, revision: reply.revision };
      showText(reply.body.text || '');
    } catch (error) {
      return blockFailed(id, error);
    }
    return null;
  }

  /**
   * A command's or service's runs, drawn beneath the text block. While
   * its pane runs the block shows the screen, read only when the list
   * moved (`tick` false), as for any other pane; once it stops, the
   * chosen run's output, read when `needsOutput` says so. A run the host
   * no longer keeps is dropped and the listing read once more. `opts.tick`
   * is a poll's refresh; `opts.retried` marks that second reading.
   */
  async function loadRuns(id, s, { tick = false, retried = false }) {
    let runs;
    try {
      runs = (await call(API.runs, id)).body.runs || [];
    } catch (error) {
      if (!toldToWait(error)) forgetRunRead(id);
      return blockFailed(id, error);
    }
    if (state.open !== id) return null;
    const live = isLive(s);
    const run = defaultRun(runs, state.run);
    drawRuns(runs, live ? null : run, live);
    if (live || !run) {
      state.runRead = null;
      return tick ? null : readScreen(id);
    }
    if (!needsOutput(state.runRead, run)) return null;
    const key = `${API.runOutput} ${id} ${run.n}`;
    try {
      const reply = await call(API.runOutput, id, undefined, '', run.n);
      if (state.open !== id || !isCurrent(state.held[key], reply)) return null;
      state.held[key] = { epoch: reply.epoch, revision: reply.revision };
      state.runRead = { n: run.n, ended_ms: run.ended_ms };
      $('runs-note').textContent = reply.body.truncated ? `Showing the last lines of run ${run.n}.` : '';
      showText(reply.body.text || '');
    } catch (error) {
      if (toldToWait(error)) return null;
      forgetRunRead(id);
      if (!retried && error instanceof HttpError && error.code === 'no_run') {
        state.run = null;
        return loadRuns(id, s, { tick, retried: true });
      }
      return blockFailed(id, error);
    }
    return null;
  }

  /**
   * After a failed read, so the next poll draws the output again: the
   * drawn mark and the held revisions would both call it already read.
   */
  function forgetRunRead(id) {
    state.runRead = null;
    $('runs-note').textContent = '';
    for (const key of Object.keys(state.held)) {
      if (key.startsWith(`${API.runOutput} ${id} `)) delete state.held[key];
    }
  }

  /**
   * The run list: a button per run, newest first, that shows its output;
   * while the pane runs, plain rows, since the block shows the screen.
   */
  function drawRuns(runs, chosen, live) {
    const list = $('run-list');
    list.replaceChildren();
    const now = Date.now();
    for (const run of [...runs].sort((a, b) => b.n - a.n)) {
      const row = runRow(run, now);
      const item = document.createElement('li');
      const body = document.createElement(live ? 'div' : 'button');
      body.className = 'row run';
      if (!live) {
        body.type = 'button';
        if (chosen && chosen.n === run.n) body.setAttribute('aria-current', 'true');
        body.addEventListener('click', () => {
          state.run = run.n;
          state.runRead = null;
          $('runs-note').textContent = '';
          serial(loadSession);
        });
      }
      const name = document.createElement('div');
      name.className = 'name';
      name.textContent = row.label;
      const meta = document.createElement('div');
      meta.className = 'meta';
      meta.textContent = row.meta;
      body.append(name, meta);
      if (row.artifacts.length > 0) {
        const files = document.createElement('div');
        files.className = 'meta artifacts';
        files.textContent = `Files: ${row.artifacts.join(', ')}`;
        body.append(files);
      }
      item.append(body);
      list.append(item);
    }
    if (runs.length === 0) $('runs-note').textContent = 'No runs yet.';
    else if (live) $('runs-note').textContent = '';
    $('runs').hidden = false;
  }

  /**
   * The last turns of `id`'s conversation, read against its list entry
   * `entry` and marked once drawn, so the next refresh skips while the
   * entry stays put; a read that fails or is discarded leaves no mark.
   */
  async function readLatest(id, entry) {
    const previous = state.readMark;
    state.readMark = null;
    if (!(await loadConversation(id, null))) return null;
    state.readMark = entryMark(entry);
    // The hook may arrive before the transcript has the turn's last
    // line, and after a stop the entry goes quiet, so a turn's
    // boundary is read once more a moment later.
    if (turnBoundary(previous, state.readMark)) {
      const mark = state.readMark;
      clearConfirm();
      state.readMark = mark;
      state.confirm = setTimeout(() => {
        state.confirm = null;
        state.readMark = null;
        serial(loadSession);
      }, POLL_FAST_MS);
    }
    return null;
  }

  /**
   * A conversation page, the last turns or those before turn `before`,
   * merged into the turns held; true when it was drawn. A session that
   * has not started its conversation answers `no_conversation`, which is
   * said in the block and is not an error. An answer that comes after
   * its opening ended changes nothing.
   */
  async function loadConversation(id, before) {
    const key = `${API.conversation} ${id}`;
    const opening = state.opening;
    const stale = () => state.open !== id || state.opening !== opening;
    try {
      const reply = await call(API.conversation, id, undefined, conversationQuery(before));
      if (stale() || !isCurrent(state.held[key], reply)) return false;
      state.held[key] = { epoch: reply.epoch, revision: reply.revision };
      // Another transcript (a new conversation under the same session)
      // shares no turn numbers with the one held.
      if (reply.body.resume_id !== state.resumeId) {
        state.turns = [];
        $('turn-list').replaceChildren();
      }
      state.resumeId = reply.body.resume_id;
      state.turns = mergeTurns(state.turns, reply.body);
      // Older turns land above the reader. The browser's scroll anchoring
      // may or may not hold their place, so move them by however far the
      // first turn held has moved.
      const held = before ? $('turn-list').firstElementChild : null;
      const top = held && held.getBoundingClientRect().top;
      drawTurns();
      if (held) window.scrollBy(0, held.getBoundingClientRect().top - top);
      return true;
    } catch (error) {
      if (stale()) return false;
      // A failed request for older turns must not hide the turns held.
      if (before && error instanceof HttpError && error.status !== 401) {
        if (state.open === id) $('earlier-error').textContent = error.message;
        return false;
      }
      await blockFailed(id, error);
      return false;
    }
  }

  async function loadEarlier() {
    const id = state.open;
    if (!id || state.turns.length === 0) return null;
    const opening = state.opening;
    $('earlier').disabled = true;
    $('earlier-error').textContent = '';
    try {
      // The lowest turn is read when this request's turn in the queue
      // comes: a refresh queued before it may have replaced the turns.
      await serial(async () => {
        if (state.open !== id || state.opening !== opening || state.codexTerminal) return null;
        const lowest = earlierBefore(state.turns);
        if (lowest == null) return null;
        await loadConversation(id, lowest);
        return null; // serial's callers all resolve to null
      });
    } finally {
      // Another opening's button is its own read's to enable.
      if (state.opening === opening) $('earlier').disabled = false;
    }
    return null;
  }

  /** The screen, or the host's message, in the session's text block. */
  function showText(text) {
    $('turns').hidden = true;
    $('session-text').hidden = false;
    $('session-text').textContent = text;
  }

  /**
   * A read for the open session failed: a 401 says why, anything else in
   * the block, but one to slow down leaves what is drawn.
   */
  async function blockFailed(id, error) {
    if (toldToWait(error)) return null;
    if (error instanceof HttpError && error.status !== 401) {
      if (state.open === id) showText(error.message);
      return null;
    }
    return failed(error);
  }

  // Each drawn turn's slots and the data each was last drawn from.
  const turnViews = new WeakMap();

  /**
   * The held turns, oldest first. A turn already drawn is never moved or
   * detached, and only its slots whose data changed are redrawn: a box
   * put back into the page loses its sideways scroll in Chromium and
   * WebKit (spikes/20261215-0002-scroll-redraw), and an open "N steps"
   * stays open.
   */
  function drawTurns() {
    const list = $('turn-list');
    const now = Date.now();
    const wanted = new Set(state.turns.map((t) => String(t.n)));
    for (const article of Array.from(list.children)) {
      if (!wanted.has(article.dataset.n)) article.remove();
    }
    // Both the held turns and the articles left are in turn order, so a
    // turn not drawn yet goes before the first article past it.
    let next = list.firstElementChild;
    for (const turn of state.turns) {
      let article = next;
      if (article && article.dataset.n === String(turn.n)) {
        next = article.nextElementSibling;
      } else {
        article = newTurn(turn.n);
        list.insertBefore(article, next);
      }
      fillTurn(article, turn, now);
    }
    $('turns-empty').hidden = state.turns.length > 0;
    $('earlier').hidden = state.turns.length === 0 || state.turns[0].n <= 1;
    $('session-text').hidden = true;
    $('turns').hidden = false;
    // The view goes to the last turn once, when the session is opened;
    // a refresh leaves the reader where they are.
    if (state.scrollToEnd && list.lastElementChild) {
      state.scrollToEnd = false;
      list.lastElementChild.scrollIntoView({ block: 'start' });
    }
  }

  /** A turn's article with its fixed slots, each hidden until it has something. */
  function newTurn(n) {
    const article = document.createElement('article');
    article.className = 'turn';
    article.dataset.n = String(n);
    const slot = (tag, className) => {
      const el = document.createElement(tag);
      if (className) el.className = className;
      el.hidden = true;
      article.append(el);
      return el;
    };
    const meta = slot('p', 'meta');
    meta.hidden = false;
    // Not `meta`: every `.turn > .meta` is a turn's `Turn N` line.
    const cut = slot('p', 'cut');
    cut.textContent = 'This turn was cut to fit.';
    const prompt = slot('div', 'prompt');
    const steps = slot('details');
    const summary = document.createElement('summary');
    const ol = document.createElement('ol');
    steps.append(summary, ol);
    const answer = slot('div', 'answer');
    const silent = slot('p', 'silent');
    turnViews.set(article, { meta, cut, prompt, steps, summary, ol, answer, silent, drawn: {} });
    return article;
  }

  /** Redraws the slots of `article` whose data changed since it was last drawn. */
  function fillTurn(article, turn, now) {
    const view = turnViews.get(article);
    const drawn = view.drawn;
    const meta = [`Turn ${turn.n}`, sinceText(turn.at_ms, now)].filter(Boolean).join(' · ');
    if (view.meta.textContent !== meta) view.meta.textContent = meta;
    view.cut.hidden = !turn.truncated;
    const user = turn.user || '';
    if (drawn.user !== user) {
      drawn.user = user;
      view.prompt.textContent = user;
      view.prompt.hidden = !user;
    }
    const activity = turn.activity || [];
    const steps = activity.map((a) => `${a.error ? '!' : ' '}${a.line}`).join('\n');
    if (drawn.steps !== steps) {
      drawn.steps = steps;
      view.summary.textContent = activity.length === 1 ? '1 step' : `${activity.length} steps`;
      view.ol.replaceChildren();
      for (const a of activity) {
        const step = document.createElement('li');
        if (a.error) step.className = 'is-error';
        step.textContent = a.line;
        view.ol.append(step);
      }
      view.steps.hidden = activity.length === 0;
    }
    const answer = turn.final_text || '';
    if (drawn.answer !== answer) {
      drawn.answer = answer;
      drawAnswer(view.answer, answer);
      view.answer.hidden = !answer;
    }
    const silent = turn.silent ? silentLine(turn.silent) : '';
    if (drawn.silent !== silent) {
      drawn.silent = silent;
      view.silent.textContent = silent;
      view.silent.hidden = !silent;
    }
  }

  /**
   * An answer redrawn because its text changed (the working turn's).
   * Each code block or table that continues the one drawn before it in
   * the same place gets that one's sideways scroll back.
   */
  function drawAnswer(holder, text) {
    const boxes = () => Array.from(holder.querySelectorAll('pre, .table-scroll'));
    const before = boxes().map((b) => ({ left: b.scrollLeft, text: b.textContent }));
    if (!text) {
      holder.textContent = '';
      return;
    }
    renderAnswer(document, holder, text);
    boxes().forEach((box, i) => {
      const was = before[i];
      if (was && was.left > 0 && box.textContent.startsWith(was.text)) box.scrollLeft = was.left;
    });
  }

  function newOp() {
    const bytes = new Uint8Array(16);
    crypto.getRandomValues(bytes);
    return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
  }

  const NOT_SENT = 'Not sent: the host asked this page to slow down. The box still holds it; send it again in a moment.';

  async function send() {
    const id = state.open;
    const text = $('reply-text').value.trim();
    if (!id || !text) return null;
    // The same text to the same session keeps its op, so a retry after
    // a lost reply is answered from the host's log, not typed twice.
    if (!state.pending || state.pending.session !== id || state.pending.text !== text) {
      state.pending = { session: id, text, op: newOp() };
    }
    $('send').disabled = true;
    $('reply-status').textContent = 'Sending…';
    try {
      await call(API.send, id, { op: state.pending.op, text });
      state.pending = null;
      // Read after the await: what was typed mid-flight stays. An unchanged
      // box is not rewritten, because setting `.value` moves the caret.
      const box = $('reply-text');
      const rest = afterSend(box.value, text);
      if (rest !== box.value) box.value = rest;
      $('reply-status').textContent = 'Sent.';
    } catch (error) {
      if (error instanceof HttpError && error.status === 403 && error.code === 'scope') {
        $('reply-status').textContent = 'This device reads only.';
        try { state.me = (await call(API.me)).body; $('scope').textContent = state.me.scope; } catch (_) { /* the next poll says */ }
        await serial(loadSession);
      } else if (error instanceof HttpError && error.status === 401) {
        await unauthorized();
      } else if (toldToWait(error)) {
        $('reply-status').textContent = NOT_SENT;
      } else if (error instanceof HttpError) {
        $('reply-status').textContent = error.message;
      } else {
        $('reply-status').textContent = 'Not sure it went. The box still holds it: send it again unchanged and it will not be typed twice.';
      }
    } finally {
      $('send').disabled = false;
    }
    return null;
  }

  // --- a standing agent's items board, under the reply box

  // The open session's board: the agent's name, the items last read, how many
  // closed ones that reply left out, their board, why the last read was
  // refused, the choices and own-words text not yet sent (page memory,
  // dropped when another session is opened, as the reply box is), the send
  // whose reply was lost, and each drawn card by key.
  const items = {
    name: null,
    list: null,
    closedLeftOut: 0,
    board: null,
    refused: null,
    staged: new Map(),
    own: new Map(),
    pending: null,
    sending: false,
    cards: new Map(),
  };

  const ITEM_GROUPS = [
    { id: 'items-needs', title: 'Needs you', rows: (b) => b.needsYou },
    { id: 'items-answered', title: 'Answered', rows: (b) => b.answered },
    { id: 'items-waiting', title: 'Waiting', rows: (b) => b.waiting },
  ];

  const itemList = (group) => $(group.id).querySelector('.item-list');

  /** Whether this device may answer: control scope, and not paired as an agent. */
  function canAnswer() {
    return Boolean(state.me && state.me.scope === 'control' && !state.me.agent);
  }

  function dayStart() {
    const d = new Date();
    d.setHours(0, 0, 0, 0);
    return d.getTime();
  }

  function storedItemsOpen() {
    try { return readItemsOpen(JSON.parse(localStorage.getItem(ITEMS_OPEN_KEY))); } catch (_) { return []; }
  }

  /** Keeps the fold of the board on screen: folded until opened, per agent. */
  function saveItemsOpen() {
    if (!items.name) return;
    const open = new Set(storedItemsOpen());
    if ($('items').open) open.add(items.name);
    else open.delete(items.name);
    try { localStorage.setItem(ITEMS_OPEN_KEY, JSON.stringify(Array.from(open))); } catch (_) { /* kept for this visit only */ }
  }

  /** No board: what was drawn and chosen goes. */
  function resetItems() {
    items.name = null;
    items.list = null;
    items.closedLeftOut = 0;
    items.board = null;
    items.refused = null;
    items.staged = new Map();
    items.own = new Map();
    items.pending = null;
    items.cards = new Map();
    for (const group of ITEM_GROUPS) itemList(group).replaceChildren();
    $('items').hidden = true;
    $('items-status').textContent = '';
  }

  /**
   * The open session's items, when it is a standing agent. A refusal
   * other than `not_found` is said in the board's place, with any cards
   * already drawn left under it, and one to slow down changes nothing;
   * the reply box is not touched either way.
   */
  async function loadItems(id) {
    const name = standingName(state.sessions[id]);
    if (state.open !== id) return null;
    if (!name) {
      if (items.name) resetItems();
      return null;
    }
    if (items.name !== name) {
      resetItems();
      items.name = name;
      $('items').open = storedItemsOpen().includes(name);
    }
    const key = `${API.items} ${name}`;
    try {
      const reply = await call(API.items, name);
      if (state.open !== id || items.name !== name || !isCurrent(state.held[key], reply)) return null;
      state.held[key] = { epoch: reply.epoch, revision: reply.revision };
      items.list = reply.body.items || [];
      items.closedLeftOut = reply.body.closed_left_out || 0;
      items.refused = null;
    } catch (error) {
      if (!(error instanceof HttpError) || error.status === 401) return failed(error);
      if (toldToWait(error) || state.open !== id || items.name !== name) return null;
      if (error.code === 'not_found') {
        items.list = null;
        items.board = null;
        items.refused = null;
      } else {
        items.refused = error.message;
      }
    }
    drawItems();
    return null;
  }

  /** The board from what is held: groups, cards, the count, Send. */
  function drawItems() {
    if (!items.name || (!items.list && !items.refused)) {
      $('items').hidden = true;
      return;
    }
    const session = state.sessions[state.open];
    if (items.list) items.board = itemBoard(items.list, dayStart());
    const board = items.board || itemBoard([], 0);
    // Choices whose row left Needs you, or whose word is gone, go.
    const kept = stagedSend(board, items.staged, items.own);
    items.staged = kept.staged;
    items.own = kept.own;
    $('items').hidden = false;
    $('items-title').textContent = items.board ? itemsHeader(board) : 'Items';
    $('items-note').hidden = !items.refused;
    $('items-note').textContent = items.refused
      ? `The items could not be read: ${items.refused}.${items.cards.size ? ' What is below is not current.' : ''}`
      : '';
    const ctx = {
      control: canAnswer(),
      gate: itemGate(session),
      codex: Boolean(session && session.kind === 'codex'),
    };
    placeCards(board, ctx);
    for (const group of ITEM_GROUPS) {
      const rows = group.rows(board);
      $(group.id).hidden = rows.length === 0;
      const title = `${group.title} ${rows.length}`;
      if ($(`${group.id}-title`).textContent !== title) $(`${group.id}-title`).textContent = title;
    }
    $('items-done').textContent = doneLine(board, items.closedLeftOut);
    $('items-done').hidden = !items.board;
    drawSend();
  }

  /**
   * Each row's card in its group, in order. Cards are kept by key and
   * the unwanted ones taken out first; a card already in place is never
   * moved, since moving a node drops the focus inside it (an own-words
   * answer being typed), and `moveBefore`, which keeps it, is not in
   * Safari.
   */
  function placeCards(board, ctx) {
    const where = new Map();
    for (const group of ITEM_GROUPS) {
      for (const item of group.rows(board)) where.set(item.key, group.id);
    }
    for (const group of ITEM_GROUPS) {
      for (const card of Array.from(itemList(group).children)) {
        if (where.get(card.dataset.key) !== group.id) card.remove();
      }
    }
    for (const key of Array.from(items.cards.keys())) {
      if (!where.has(key)) items.cards.delete(key);
    }
    for (const group of ITEM_GROUPS) {
      const list = itemList(group);
      let next = list.firstElementChild;
      for (const item of group.rows(board)) {
        let card = items.cards.get(item.key);
        if (!card) {
          card = newItemCard(item.key);
          items.cards.set(item.key, card);
        }
        if (card.el === next) next = next.nextElementSibling;
        else list.insertBefore(card.el, next);
        fillItemCard(card, item, ctx);
      }
    }
  }

  /** An item's card with its fixed slots, each hidden until it has something. */
  function newItemCard(key) {
    const el = document.createElement('article');
    el.className = 'item';
    el.dataset.key = key;
    const slot = (tag, className) => {
      const made = document.createElement(tag);
      if (className) made.className = className;
      made.hidden = true;
      el.append(made);
      return made;
    };
    const head = slot('p', 'item-head');
    head.hidden = false;
    const keyName = document.createElement('strong');
    keyName.textContent = key;
    const title = document.createElement('span');
    head.append(keyName, ' ', title);
    const body = slot('p', 'item-body');
    const detail = slot('details', 'item-detail');
    const summary = document.createElement('summary');
    summary.textContent = 'Detail';
    const detailText = document.createElement('div');
    const leftOut = document.createElement('p');
    leftOut.className = 'meta';
    leftOut.hidden = true;
    detail.append(summary, detailText, leftOut);
    const status = slot('p', 'meta item-status');
    const extra = slot('p', 'meta item-extra');
    const options = slot('div', 'item-options');
    const own = slot('div', 'item-own');
    return { el, key, title, body, detail, detailText, leftOut, status, extra, options, own, input: null, buttons: new Map(), drawn: {} };
  }

  /**
   * The card's own-words input, made the first time "other" is chosen.
   * While its draft is live it is never replaced and its value never
   * set, so what is typed in it survives every redraw; `dropOwnInput`
   * takes it once the item is answered.
   */
  function ownInput(card) {
    if (card.input) return card.input;
    const label = document.createElement('label');
    const input = document.createElement('input');
    input.type = 'text';
    input.maxLength = OWN_MAX;
    input.autocomplete = 'off';
    input.placeholder = 'Your answer';
    input.id = `item-own-${card.key}`;
    label.htmlFor = input.id;
    label.textContent = `${card.key} in your words`;
    input.addEventListener('input', () => {
      if (items.staged.get(card.key) === OWN_CHOICE) items.own.set(card.key, input.value);
      drawSend();
    });
    card.own.append(label, input);
    card.input = input;
    return input;
  }

  /** A spent draft goes, so a question asked again starts empty. */
  function dropOwnInput(card) {
    card.own.replaceChildren();
    card.input = null;
  }

  /** Redraws the slots of `card` whose data changed since it was last drawn. */
  function fillItemCard(card, item, ctx) {
    const drawn = card.drawn;
    if (drawn.title !== item.title) {
      drawn.title = item.title;
      card.title.textContent = item.title;
    }
    const body = item.body || '';
    const bodyCut = (item.body_shortened || 0) > 0;
    if (drawn.body !== body || drawn.bodyCut !== bodyCut) {
      drawn.body = body;
      drawn.bodyCut = bodyCut;
      card.body.textContent = bodyCut ? `${body} (shortened for this reply)`.trimStart() : body;
      card.body.hidden = !body && !bodyCut;
    }
    const detail = item.detail || '';
    const left = item.detail_left_out || 0;
    const cut = item.detail_shortened || 0;
    if (drawn.detail !== detail || drawn.left !== left || drawn.cut !== cut) {
      drawn.detail = detail;
      drawn.left = left;
      drawn.cut = cut;
      if (detail) renderAnswer(document, card.detailText, detail);
      else card.detailText.textContent = '';
      // The host still has the first; the second it cut when it stored them.
      const notes = [];
      if (cut > 0) notes.push(`${cut} characters left out of this reply`);
      if (left > 0) notes.push(`${left} more characters were cut by the cap`);
      card.leftOut.textContent = notes.join(' · ');
      card.leftOut.hidden = notes.length === 0;
      card.detail.hidden = !detail && notes.length === 0;
    }
    let due = false;
    let status = '';
    let extra = '';
    let open = false;
    if (item.answer) {
      dropOwnInput(card);
      status = `answered "${item.answer.words}", not yet carried out`;
    } else if (ticketFired(item)) {
      status = item.waits_on.ticket.fired;
      extra = firedDelivery(item, ctx.codex);
    } else if (item.state === 'waiting') {
      due = Boolean(item.due);
      status = waitLine(item);
      extra = item.waits_on && item.waits_on.next ? `then: ${item.waits_on.next}` : '';
    } else {
      open = true;
      if (item.state === 'owner_todo') status = 'for you to do';
    }
    const line = JSON.stringify([due, status]);
    if (drawn.status !== line) {
      drawn.status = line;
      card.status.replaceChildren();
      if (due) {
        const mark = document.createElement('strong');
        mark.className = 'due';
        mark.textContent = 'due';
        card.status.append(mark, status ? ' ' : '');
      }
      card.status.append(status);
      card.status.hidden = !due && !status;
    }
    if (drawn.extra !== extra) {
      drawn.extra = extra;
      card.extra.textContent = extra;
      card.extra.hidden = !extra;
    }
    fillOptions(card, item, open, ctx);
  }

  /**
   * A card's choices: buttons for a device that answers, a list for one
   * that reads. Rebuilt only when the words change, so a tap's button
   * keeps its focus; pressed and disabled are set in place.
   */
  function fillOptions(card, item, open, ctx) {
    const words = open ? itemWords(item) : [];
    const other = open && offersOther(item);
    const shape = JSON.stringify([ctx.control, words, other]);
    if (card.drawn.options !== shape) {
      card.drawn.options = shape;
      card.options.replaceChildren();
      card.buttons = new Map();
      if (ctx.control) {
        for (const w of words) card.options.append(optionButton(card, item.key, w.word, w.recommended ? `${w.word} (recommended)` : w.word, w.consequence));
        if (other) card.options.append(optionButton(card, item.key, OWN_CHOICE, 'other', 'answer in your own words'));
      } else if (words.length) {
        const list = document.createElement('ul');
        for (const w of words) {
          const li = document.createElement('li');
          const label = w.recommended ? `${w.word} (recommended)` : w.word;
          li.textContent = w.consequence ? `${label}: ${w.consequence}` : label;
          list.append(li);
        }
        card.options.append(list);
      }
      card.options.hidden = !card.options.firstChild;
    }
    const chosen = items.staged.get(item.key);
    for (const [word, button] of card.buttons) {
      const pressed = String(chosen === word);
      if (button.getAttribute('aria-pressed') !== pressed) button.setAttribute('aria-pressed', pressed);
      const disabled = Boolean(ctx.gate) || items.sending;
      if (button.disabled !== disabled) button.disabled = disabled;
    }
    const writing = ctx.control && other && chosen === OWN_CHOICE;
    if (writing) ownInput(card);
    card.own.hidden = !writing;
  }

  /** One choice's button, its consequence printed under the word: a phone has no hover. */
  function optionButton(card, key, word, label, consequence) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'option';
    button.setAttribute('aria-pressed', 'false');
    const name = document.createElement('span');
    name.className = 'word';
    name.textContent = label;
    button.append(name);
    if (consequence) {
      const what = document.createElement('span');
      what.className = 'consequence';
      what.textContent = consequence;
      button.append(what);
    }
    // A tap chooses; a tap on the chosen one takes it back; another
    // word replaces it.
    button.addEventListener('click', () => {
      const chosen = items.staged.get(key) === word;
      if (chosen) {
        items.staged.delete(key);
      } else {
        items.staged.set(key, word);
        if (word === OWN_CHOICE) items.own.set(key, card.input ? card.input.value : '');
      }
      drawItems();
      if (!chosen && word === OWN_CHOICE && card.input) card.input.focus();
    });
    card.buttons.set(word, button);
    return button;
  }

  /** Send's label and whether it can go, with the reason when it cannot. */
  function drawSend() {
    const control = canAnswer() && Boolean(items.board);
    $('items-send').hidden = !control;
    $('items-blocked').hidden = true;
    if (!control) return;
    const { send } = stagedSend(items.board, items.staged, items.own);
    const n = send.answers.length + send.own.length;
    const gate = itemGate(state.sessions[state.open]);
    const label = sendLabel(n);
    if ($('items-send').textContent !== label) $('items-send').textContent = label;
    $('items-send').disabled = n === 0 || Boolean(gate) || items.sending;
    if (gate && items.staged.size > 0) {
      $('items-blocked').textContent = `Cannot be sent: ${gate}`;
      $('items-blocked').hidden = false;
    }
  }

  const ITEMS_NOT_SENT = 'Not sent: the host asked this page to slow down. Your choices are kept; send them again in a moment.';

  /**
   * Sends the chosen answers. The op is kept only for the same send
   * after one that got no answer, which the host answers from its log;
   * any reply but a 429 drops it, since a refusal is logged under it
   * too; a 429 never reached that log, and an earlier try may have.
   */
  async function sendItems() {
    const id = state.open;
    const name = items.name;
    if (!id || !name || !items.board || items.sending) return null;
    const { send } = stagedSend(items.board, items.staged, items.own);
    if (send.answers.length + send.own.length === 0) return null;
    const shape = JSON.stringify([name, send.answers, send.own]);
    if (!items.pending || items.pending.shape !== shape) items.pending = { shape, op: newOp() };
    items.sending = true;
    drawItems();
    $('items-status').textContent = 'Sending…';
    let reread = false;
    try {
      await call(API.answer, name, { op: items.pending.op, answers: send.answers, own: send.own });
      items.pending = null;
      if (items.name === name) {
        // Only what was sent and is still chosen the same way goes.
        for (const a of send.answers) {
          if (items.staged.get(a.key) === a.word) items.staged.delete(a.key);
        }
        for (const o of send.own) {
          if (items.staged.get(o.key) === OWN_CHOICE && ownText(items.own.get(o.key)) === o.text) {
            items.staged.delete(o.key);
            items.own.delete(o.key);
          }
          // Not left to the reread: the question may be asked again before it.
          const card = items.cards.get(o.key);
          if (card && card.input && ownText(card.input.value) === o.text) dropOwnInput(card);
        }
        $('items-status').textContent = 'Recorded. Typed into the session when it is between turns.';
      }
      reread = true;
    } catch (error) {
      if (error instanceof HttpError && !toldToWait(error)) items.pending = null;
      if (error instanceof HttpError && error.status === 403 && error.code === 'scope') {
        $('items-status').textContent = 'This device reads only.';
        try { state.me = (await call(API.me)).body; $('scope').textContent = state.me.scope; } catch (_) { /* the next poll says */ }
        reread = true;
      } else if (error instanceof HttpError && error.status === 401) {
        items.sending = false;
        return unauthorized();
      } else if (toldToWait(error)) {
        if (items.name === name) $('items-status').textContent = ITEMS_NOT_SENT;
      } else if (error instanceof HttpError) {
        if (items.name === name) $('items-status').textContent = error.message;
        reread = true;
      } else if (items.name === name) {
        $('items-status').textContent = 'Not sure it went. Send again: an answer is never recorded twice.';
      }
    } finally {
      items.sending = false;
      // Whichever board is open now was drawn disabled.
      drawItems();
    }
    if (reread) await serial(() => loadItems(id));
    return null;
  }

  // --- the pinned files

  /**
   * The pins section, from any view. The open session is closed first,
   * so no hidden session keeps being read; an unsent reply goes, as
   * with Back.
   */
  function openPins() {
    closeSession();
    state.section = 'pins';
    state.ticket = null;
    markSection();
    if (!state.pinsDrawn) $('pins-status').textContent = 'Loading…';
    show('pins');
    serial(loadPins);
  }

  /** Back from the pins goes to the session list. */
  function closePins() {
    state.section = 'sessions';
    markSection();
    showCurrent();
  }

  /**
   * Walks every space's sets and draws their file pins, while the
   * section is open. A space whose sets are refused gets a line and the
   * others still draw; a request that got no answer, or one to slow
   * down, leaves what is drawn and the walk to the next answered poll.
   * Nothing is cached between walks.
   */
  async function loadPins() {
    if (state.section !== 'pins') return null;
    state.pinsMark = state.listMark;
    let spaces;
    try {
      spaces = (await call(API.spaces)).body.spaces || [];
    } catch (error) {
      if (toldToWait(error)) return pinsLater();
      if (error instanceof HttpError && error.status !== 401) {
        $('pins-status').textContent = error.message;
        return null;
      }
      if (!(error instanceof HttpError)) state.pinsMark = null;
      return failed(error);
    }
    const setsBySpace = {};
    const errors = [];
    for (const space of spaces) {
      try {
        setsBySpace[space.id] = (await call(API.sets, space.id)).body.sets || [];
      } catch (error) {
        if (toldToWait(error)) return pinsLater();
        if (error instanceof HttpError && error.status !== 401) {
          errors.push(`${space.name}: ${error.message}`);
          continue;
        }
        if (!(error instanceof HttpError)) state.pinsMark = null;
        return failed(error);
      }
    }
    if (state.section !== 'pins') return null;
    drawPins(pinGroups(spaces, setsBySpace, state.loaded.projects), errors);
    return null;
  }

  /** The walk was cut short: the next answered poll makes it again. */
  function pinsLater() {
    state.pinsMark = null;
    return null;
  }

  /** A heading per set, then a row per pinned file: its path and project. */
  function drawPins(groups, errors) {
    state.pinsDrawn = true;
    $('pins-status').textContent = groups.length === 0 && errors.length === 0 ? 'No pinned files.' : '';
    const problems = $('pins-errors');
    problems.replaceChildren();
    for (const line of errors) {
      const p = document.createElement('p');
      p.className = 'meta';
      p.textContent = line;
      problems.append(p);
    }
    const root = $('pin-groups');
    root.replaceChildren();
    for (const { set, space, rows } of groups) {
      const heading = document.createElement('h3');
      heading.textContent = set.name;
      const where = document.createElement('p');
      where.className = 'meta';
      where.textContent = space.name;
      root.append(heading, where);
      for (const { path, project } of rows) {
        const row = document.createElement('div');
        row.className = 'row';
        const name = document.createElement('div');
        name.className = 'name path';
        name.textContent = path;
        const meta = document.createElement('div');
        meta.className = 'meta';
        meta.textContent = project.name;
        row.append(name, meta);
        root.append(row);
      }
    }
  }

  // --- the Tickets section: read only; a socket frame never reads it

  /** The header's buttons say which section is shown. */
  function markSection() {
    for (const [id, section] of [['to-sessions', 'sessions'], ['to-tickets', 'tickets'], ['pins-open', 'pins']]) {
      if (state.section === section) $(id).setAttribute('aria-current', 'page');
      else $(id).removeAttribute('aria-current');
    }
  }

  /**
   * To the ticket index. An open session is closed first, as Back does,
   * so nothing hidden is read for it.
   */
  function toTickets() {
    if (state.open) closeSession();
    state.section = 'tickets';
    state.ticket = null;
    markSection();
    drawTicketsView();
    showCurrent();
    serial(() => loadTickets(null));
  }

  /** Back to the session list, read at once if it moved. */
  function toSessions() {
    state.section = 'sessions';
    state.ticket = null;
    markSection();
    showCurrent();
    poll({ atOnce: true });
  }

  function openTicket(id) {
    state.ticket = id;
    state.drawnTicket = null;
    $('decisions').replaceChildren();
    $('ticket-gone').hidden = true;
    const summary = ((state.listing && state.listing.tickets) || []).find((t) => t.id === id);
    if (summary) drawTicketHead(summary);
    drawTicketsView();
    window.scrollTo(0, 0);
    serial(() => loadTickets(null));
  }

  /**
   * Back to the index, drawn from the listing held: it was read at the
   * held mark, so only the open ticket in that mark changes. After a
   * read over the cap nothing was drawn at that mark, so the next poll
   * reads.
   */
  function closeTicket() {
    state.ticket = null;
    state.drawnTicket = null;
    const held = state.ticketsHeld;
    state.ticketsHeld = held && !held.overCap ? { ...held, ticket: null } : null;
    if (!state.ticketsHeld) hint();
    drawTicketsView();
  }

  function drawTicketsView() {
    $('tickets-index').hidden = state.ticket != null;
    $('ticket').hidden = state.ticket == null;
  }

  /**
   * The listing, then the open ticket, read at `mark`, the `/waiting`
   * mark read before them; with none (a click), `/waiting` is read
   * here. A reply for a ticket the reader has left is dropped. No list
   * is read in this section, so it is these reads, all of them made,
   * that end a hold.
   */
  async function loadTickets(mark) {
    if (state.section !== 'tickets') return null;
    const turn = hold.turn();
    const open = state.ticket;
    let listing;
    let detail = null;
    try {
      if (!mark) {
        const reply = await call(API.waiting);
        mark = { epoch: reply.epoch, revision: reply.revision };
      }
      listing = (await call(API.tickets)).body;
      if (open) detail = await readTicket(open);
    } catch (error) {
      return ticketsFailed(error, mark, open);
    }
    if (state.section !== 'tickets') return null;
    state.listing = listing;
    drawIndex(listing);
    if (open && state.ticket === open) drawTicket(listing, detail);
    else if (open) return null;
    state.ticketsHeld = { epoch: mark.epoch, revision: mark.revision, ticket: open };
    $('tickets-status').textContent = '';
    hold.ended(turn);
    return null;
  }

  /** One ticket, or null when the host no longer has it. */
  async function readTicket(id) {
    try {
      return (await call(API.ticket, id)).body;
    } catch (error) {
      if (error instanceof HttpError && error.status === 404) return null;
      throw error;
    }
  }

  /**
   * A failed ticket read: a 401 or no answer as any request's; anything
   * else, but one to slow down, said above the tickets. The held mark
   * is dropped, so the next poll reads again though the host has not
   * moved, and it comes as a frame's hint would bring it, since no frame
   * says the host is free again. A reply over the cap (`too_large`)
   * would be refused again, so its mark is held until the host moves.
   */
  async function ticketsFailed(error, mark, open) {
    state.ticketsHeld = null;
    if (!(error instanceof HttpError) || error.status === 401) return failed(error);
    if (!toldToWait(error)) $('tickets-status').textContent = error.message;
    if (error.code === 'too_large') state.ticketsHeld = { ...mark, ticket: open, overCap: true };
    else hint();
    return null;
  }

  /** `#104 · plan · 1 waiting on you`, the standing coloured when urgent. */
  function ticketLine(t, withProject) {
    const line = document.createElement('div');
    line.className = 'meta';
    const number = t.number != null ? `${t.kind} #${t.number}` : t.kind;
    line.textContent = `${[withProject ? t.project : null, number, t.stage].filter(Boolean).join(' · ')} · `;
    const standing = document.createElement('span');
    standing.className = t.urgent ? 'standing is-urgent' : 'standing';
    standing.textContent = t.standing;
    line.append(standing);
    return line;
  }

  function ticketRow(t) {
    const row = document.createElement('button');
    row.type = 'button';
    row.className = t.waits ? 'row ticket-row is-waiting' : 'row ticket-row';
    const title = document.createElement('div');
    title.className = 'name';
    title.textContent = t.title;
    row.append(title, ticketLine(t, false));
    row.addEventListener('click', () => openTicket(t.id));
    return row;
  }

  /** The index: open tickets by project, closed ones folded beneath. */
  function drawIndex(listing) {
    const key = JSON.stringify(listing);
    if (key === state.drawnIndex) return;
    state.drawnIndex = key;
    const notice = ticketsNotice(listing);
    $('tickets-notice').hidden = notice === '';
    $('tickets-notice').textContent = notice;
    const { groups, closed } = ticketGroups(listing);
    const root = $('ticket-groups');
    root.replaceChildren();
    for (const group of groups) {
      const head = document.createElement('h3');
      head.textContent = group.project;
      root.append(head);
      for (const t of group.tickets) root.append(ticketRow(t));
    }
    $('tickets-closed').hidden = closed.length === 0;
    $('tickets-closed-title').textContent = `Closed (${closed.length})`;
    $('tickets-closed-list').replaceChildren(...closed.map(ticketRow));
    const dropped = listing.dropped || 0;
    $('tickets-dropped').hidden = dropped === 0;
    $('tickets-dropped').textContent = dropped === 1
      ? '1 older closed ticket is not listed.'
      : `${dropped} older closed tickets are not listed.`;
  }

  /** The open ticket's title, line and address, from a summary or its read. */
  function drawTicketHead(t) {
    $('ticket-title').textContent = t.title;
    $('ticket-meta').replaceChildren(ticketLine(t, true));
    // As text, not a link: the page follows nothing the host sends.
    $('ticket-url').hidden = !t.url;
    $('ticket-url').textContent = t.url || '';
  }

  /** The open ticket and its pending decisions; null when the host no longer has it. */
  function drawTicket(listing, detail) {
    const notice = listing && !listing.connected ? ticketsNotice(listing) : '';
    $('ticket-notice').hidden = notice === '';
    $('ticket-notice').textContent = notice;
    $('ticket-gone').hidden = detail != null;
    const key = JSON.stringify(detail);
    if (key === state.drawnTicket) return;
    state.drawnTicket = key;
    const root = $('decisions');
    root.replaceChildren();
    if (!detail) return;
    drawTicketHead(detail);
    const pending = pendingDecisions(detail);
    if (pending.length === 0) {
      const none = document.createElement('p');
      none.className = 'meta';
      none.textContent = 'Nothing waits on a decision.';
      root.append(none);
    }
    for (const d of pending) root.append(decisionBlock(detail, d));
  }

  /**
   * A pending decision: its name and stage, the question, the options
   * (the recommended one marked), and the files it is about, by name.
   */
  function decisionBlock(detail, d) {
    const block = document.createElement('article');
    block.className = 'decision';
    const head = document.createElement('h3');
    head.textContent = d.name;
    const meta = document.createElement('p');
    meta.className = 'meta';
    meta.textContent = [`stage ${d.stage}`, d.state === 'cancelling' ? 'cancelling' : null].filter(Boolean).join(' · ');
    const question = document.createElement('p');
    question.className = 'question';
    question.textContent = d.question;
    block.append(head, meta, question);
    if (d.multiple) {
      const many = document.createElement('p');
      many.className = 'meta';
      many.textContent = 'Any number of these';
      block.append(many);
    }
    const options = document.createElement('ul');
    options.className = 'options';
    for (const option of d.options || []) {
      const item = document.createElement('li');
      item.textContent = option;
      if (option === d.recommendation) {
        const mark = document.createElement('span');
        mark.className = 'meta';
        mark.textContent = ' (recommended)';
        item.append(mark);
      }
      options.append(item);
    }
    block.append(options);
    const files = decisionFiles(detail.attempts, detail.stages, d.stage);
    if (files.length > 0) {
      const title = document.createElement('h4');
      title.textContent = 'Files';
      const list = document.createElement('ul');
      list.className = 'files';
      for (const f of files) {
        const item = document.createElement('li');
        const name = document.createElement('div');
        name.className = 'file-name';
        name.textContent = f.name;
        const where = document.createElement('div');
        where.className = 'meta';
        where.textContent = `${f.stage} ${f.n} · Open it on the Mac or the headset.`;
        item.append(name, where);
        list.append(item);
      }
      block.append(title, list);
    }
    return block;
  }

  // --- updates: a poll, hastened by the events socket when it connects

  /** `atOnce` for the reader's own action: the list does not wait for its gap. */
  async function poll({ atOnce = false } = {}) {
    // A visibility change calls this while a timer is still pending;
    // clearing it here keeps to one polling chain.
    if (state.timer) clearTimeout(state.timer);
    state.timer = null;
    if (document.visibilityState === 'visible' && state.me) {
      state.polledAt = Date.now();
      state.polling = true;
      state.hinted = false;
      try {
        await serial(() => pollOnce(atOnce));
      } finally {
        state.polling = false;
      }
    }
    if (state.me) schedule();
  }

  /**
   * One poll's reads, in the queue. In the Tickets section the list is
   * not read: `/waiting` alone, then the tickets when its mark moved.
   * Elsewhere the list is asked for when the mark moved or a hold has
   * yet to end, and in the Pins section the pins are read after it.
   * The mark is taken from `/waiting`, read before the tickets, since a
   * ticket reply's own revision can be newer than what it carries.
   */
  async function pollOnce(atOnce) {
    try {
      const turn = hold.turn();
      const reply = await call(API.waiting);
      if (state.section === 'tickets') {
        // An answer takes down "Can't reach the host", moved or not.
        showCurrent();
        const mark = { epoch: reply.epoch, revision: reply.revision };
        if (ticketsStale(state.ticketsHeld, mark, state.ticket)) await loadTickets(mark);
        else hold.ended(turn);
        return null;
      }
      // An earlier failed poll may have put up "Can't reach the host";
      // the answer just now takes it down.
      if (state.listMark) showCurrent();
      if (!sameMark(state.listMark, reply) || hold.slowed()) {
        // Not awaited: the reload takes its own turn in this queue. The
        // pins, which are filtered by the list, are read after it. The
        // open session is asked for apart, since with no socket only
        // this poll does, and the list may be a while.
        state.pinsDue = true;
        if (atOnce) listReads.atOnce();
        else askList();
        if (state.open) sessionReads.ask();
        return null;
      }
      // A run's log grows and its end lands without moving the
      // list, so an open command or service reads its runs again.
      const open = state.open && state.sessions[state.open];
      if (open && hasRuns(open)) await loadRuns(state.open, open, { tick: true });
      // Items move without moving the list, and this read is what
      // keeps the host watching them for a `changed` frame.
      if (open && standingName(open)) await loadItems(state.open);
      // A walk that was cut short.
      if (!sameMark(state.pinsMark, state.listMark) && state.me) await loadPins();
    } catch (error) {
      await failed(error);
    }
    return null;
  }

  function schedule() {
    if (state.timer) clearTimeout(state.timer);
    state.timer = setTimeout(poll, nextDelay(Date.now(), state.polledAt, state.hinted, state.pollMs));
  }

  /**
   * A frame says the tickets may have moved: the next poll comes
   * sooner, but no sooner than 3 s after the last began. A poll in
   * flight schedules the next itself and honours the flag, so frames
   * arriving during a slow read do not queue a poll each.
   */
  function hint() {
    state.hinted = true;
    if (!state.polling) schedule();
  }

  function startUpdates() {
    state.pollMs = POLL_FAST_MS;
    schedule();
    openSocket();
  }

  function stopUpdates() {
    if (state.timer) clearTimeout(state.timer);
    state.timer = null;
    if (state.socket) {
      state.socket.onclose = null;
      state.socket.close();
      state.socket = null;
    }
  }

  function openSocket() {
    if (!state.me || state.socket) return;
    let socket;
    try {
      socket = new WebSocket(`wss://${location.host}${route(API.events).path}`);
    } catch (_) {
      return;
    }
    state.socket = socket;
    socket.onopen = () => {
      state.socketRetry = SOCKET_RETRY_MS;
      state.pollMs = POLL_SLOW_MS;
      schedule();
    };
    socket.onmessage = (event) => {
      let frame;
      try { frame = JSON.parse(event.data); } catch (_) { return; }
      if (frame.type !== 'changed' && frame.type !== 'removed' && frame.type !== 'resync_required') return;
      if (readsLater()) return;
      // The tickets are read by the poll alone; the list ignores them.
      if (state.section === 'tickets') {
        if (frame.type === 'resync_required' || ticketsOnly(frame)) hint();
        return;
      }
      const standing = state.open && standingName(state.sessions[state.open]);
      const wants = frameWants(frame, state.open, Boolean(standing));
      if (wants.list) askList();
      if (wants.session) sessionReads.ask();
    };
    socket.onclose = () => {
      state.socket = null;
      state.pollMs = POLL_FAST_MS;
      if (state.section === 'tickets') {
        hint();
      } else {
        askList();
        schedule();
      }
      const wait = state.socketRetry;
      state.socketRetry = Math.min(state.socketRetry * 2, SOCKET_RETRY_MAX_MS);
      setTimeout(openSocket, wait);
    };
  }

  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible' && state.me) poll();
  });

  document.addEventListener('DOMContentLoaded', () => {
    $('back').addEventListener('click', closeSession);
    $('pins-open').addEventListener('click', openPins);
    $('pins-back').addEventListener('click', closePins);
    $('to-sessions').addEventListener('click', toSessions);
    $('to-tickets').addEventListener('click', toTickets);
    $('ticket-back').addEventListener('click', closeTicket);
    $('back-bottom').addEventListener('click', () => backToTop(closeSession));
    $('ticket-back-bottom').addEventListener('click', () => backToTop(closeTicket));
    $('send').addEventListener('click', send);
    $('items-send').addEventListener('click', sendItems);
    $('items').addEventListener('toggle', saveItemsOpen);
    $('show-conversation').addEventListener('click', () => switchCodexView(false));
    $('show-terminal').addEventListener('click', () => switchCodexView(true));
    $('earlier').addEventListener('click', loadEarlier);
    state.view = storedView();
    syncControls();
    $('filters-toggle').addEventListener('click', toggleFilters);
    $('show-all').addEventListener('click', showEverything);
    $('search').addEventListener('input', () => {
      state.search = $('search').value;
      redraw();
    });
    for (const [id, field] of [['f-state', 'state'], ['f-kind', 'kind'], ['f-sort', 'sort']]) {
      $(id).addEventListener('change', () => {
        state.view = readView({ ...state.view, [field]: $(id).value });
        viewChanged();
      });
    }
    const invite = parseFragment(location.hash);
    // The code leaves the address bar before anything else happens.
    if (location.hash) history.replaceState(null, '', location.pathname);
    if (invite) pair(invite);
    else start();
  });
}
