// Switchboard's web page: pair a browser from the pairing window's QR,
// list the sessions (live ones by default, waiting first, narrowed by
// state, kind, project and a name search), read one (a Claude Code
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
  runs: 'GET /api/v1/sessions/{id}/runs',
  runOutput: 'GET /api/v1/sessions/{id}/runs/{n}/output',
  send: 'POST /api/v1/sessions/{id}/send',
  events: 'GET /api/v1/events',
  spaces: 'GET /api/v1/spaces',
  sets: 'GET /api/v1/spaces/{id}/sets',
  tickets: 'GET /api/v1/dispatch/tickets',
  ticket: 'GET /api/v1/dispatch/tickets/{ticket}',
};

const STORE_KEY = 'switchboard-host';
const POLL_FAST_MS = 3000;
const POLL_SLOW_MS = 20000;
const SOCKET_RETRY_MS = 5000;
const SOCKET_RETRY_MAX_MS = 60000;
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
 * filled. A ticket's id has its own name so a reader of the table, the
 * host test among them, can tell it from a project's or session's.
 */
function route(entry, id, n) {
  const [method, path] = entry.split(' ');
  const encoded = encodeURIComponent(id || '');
  return {
    method,
    path: path
      .replace('{id}', encoded)
      .replace('{ticket}', encoded)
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
 * What a session's list entry is compared by, to tell whether the open
 * conversation needs reading again: `key` is the whole entry but
 * `quiet_secs`, which ages with the clock (the host's revision leaves it
 * out too); `card` and `stop` mark a turn's boundary.
 */
function entryMark(s) {
  return {
    key: JSON.stringify({ ...s, quiet_secs: undefined }),
    card: s.card,
    stop: s.last_stop_at_ms,
  };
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
 * Only projects the page lists are kept, since the sets are not
 * filtered as the projects are; rows go top to bottom, then left to
 * right, as the Mac places the cards; a set left with no rows, and a
 * rule set, whose cards are the host's to choose, is dropped.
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
  if (!hinted) return pollMs;
  if (polledAt == null) return 0;
  return Math.max(0, polledAt + POLL_FAST_MS - now);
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
    turnBoundary,
    earlierBefore,
    afterSend,
    pinGroups,
    ticketsOnly,
    nextDelay,
    ticketsStale,
    ticketGroups,
    pendingDecisions,
    decisionFiles,
    ticketsNotice,
    parseMarkdown,
    safeHref,
    renderAnswer,
  };
}

// --- the page

if (typeof document !== 'undefined') {
  const $ = (id) => document.getElementById(id);
  const state = {
    me: null,
    listMark: null,
    open: null,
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
    // The timer of a pending confirming re-read after a turn's boundary.
    confirm: null,
    scrollToEnd: false,
    // The run the reader chose of the open command or service (null
    // follows the newest), and the `{n, ended_ms}` of the output drawn.
    run: null,
    runRead: null,
    pending: null,
    chain: Promise.resolve(),
    socket: null,
    socketRetry: SOCKET_RETRY_MS,
    pollMs: POLL_FAST_MS,
    timer: null,
    // The pins section: whether a walk has drawn it, and the `listMark`
    // the last walk filtered its pins by, null after a walk that got no
    // answer.
    pinsDrawn: false,
    pinsMark: null,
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

  async function call(entry, id, body, query, n) {
    const { method, path } = route(entry, id, n);
    const init = { method, credentials: 'same-origin', cache: 'no-store', headers: {} };
    if (body !== undefined) {
      init.headers['Content-Type'] = 'application/json';
      init.body = JSON.stringify(body);
    }
    const response = await fetch(path + (query || ''), init);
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
    notice(title, text);
  }

  /**
   * A failed request: a 401 says why; no answer says so until a later
   * poll succeeds; any other error says so only before the list was
   * ever drawn, since otherwise the page would be left blank.
   */
  async function failed(error) {
    if (error instanceof HttpError && error.status === 401) return unauthorized();
    if (!(error instanceof HttpError)) return notice(...NOTICES.unreachable);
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
    // The host is remembered only once the cookie is shown to work: a
    // browser that refused it would otherwise read its next 401 as this
    // device removed on the host.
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
    await refreshList();
    startUpdates();
    return null;
  }

  function refreshList() {
    return serial(loadList);
  }

  async function loadList() {
    let projects;
    const sessionsByProject = {};
    let mark;
    try {
      const reply = await call(API.projects);
      mark = { epoch: reply.epoch, revision: reply.revision };
      projects = reply.body.projects || [];
      for (const p of projects) {
        const r = await call(API.sessions, p.id);
        sessionsByProject[p.id] = r.body.sessions || [];
      }
    } catch (error) {
      return failed(error);
    }
    if (!isCurrent(state.listMark, mark)) return null;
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
    return null;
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
      $('reply-text').value = '';
      $('reply-status').textContent = '';
      $('session-text').textContent = '';
      state.pending = null;
      state.turns = [];
      state.resumeId = null;
      $('turn-list').replaceChildren();
      $('turns').hidden = true;
      $('earlier').hidden = true;
      $('earlier-error').textContent = '';
      state.scrollToEnd = true;
      state.run = null;
      state.runRead = null;
      $('run-list').replaceChildren();
      $('runs-note').textContent = '';
      $('runs').hidden = true;
      clearConfirm();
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

  async function loadSession() {
    const id = state.open;
    const s = state.sessions[id];
    if (!s) return null;
    $('session-name').textContent = s.name;
    $('session-meta').textContent = metaText(s, Date.now());
    $('session-waiting').hidden = !s.waiting;
    $('session-waiting').textContent = s.waiting_reason ? `Waiting on you: ${s.waiting_reason}` : 'Waiting on you';
    const canReply = state.me && state.me.scope === 'control';
    $('reply').hidden = !canReply || s.prompt_refusal != null;
    $('session-refusal').hidden = !canReply || s.prompt_refusal == null;
    $('session-refusal').textContent = s.prompt_refusal ? `No reply from here: ${s.prompt_refusal}` : '';
    if (s.kind === 'claude') {
      // Another session's print moves the list but not this entry; the
      // conversation it was read against is still the one drawn.
      if (state.readMark && state.readMark.key === entryMark(s).key) return null;
      return readLatest(id, s);
    }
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
      forgetRunRead(id);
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
   * said in the block and is not an error.
   */
  async function loadConversation(id, before) {
    const key = `${API.conversation} ${id}`;
    try {
      const reply = await call(API.conversation, id, undefined, conversationQuery(before));
      if (state.open !== id || !isCurrent(state.held[key], reply)) return false;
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
    $('earlier').disabled = true;
    $('earlier-error').textContent = '';
    try {
      // The lowest turn is read when this request's turn in the queue
      // comes: a refresh queued before it may have replaced the turns.
      await serial(async () => {
        if (state.open !== id) return null;
        const lowest = earlierBefore(state.turns);
        if (lowest == null) return null;
        await loadConversation(id, lowest);
        return null; // serial's callers all resolve to null
      });
    } finally {
      $('earlier').disabled = false;
    }
    return null;
  }

  /** The screen, or the host's message, in the session's text block. */
  function showText(text) {
    $('turns').hidden = true;
    $('session-text').hidden = false;
    $('session-text').textContent = text;
  }

  /** A read for the open session failed: a 401 says why, anything else in the block. */
  async function blockFailed(id, error) {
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
   * others still draw; a request that got no answer leaves the walk to
   * the next answered poll. Nothing is cached between walks.
   */
  async function loadPins() {
    if (state.section !== 'pins') return null;
    state.pinsMark = state.listMark;
    let spaces;
    try {
      spaces = (await call(API.spaces)).body.spaces || [];
    } catch (error) {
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

  /** Back to the session list, read at once. */
  function toSessions() {
    state.section = 'sessions';
    state.ticket = null;
    markSection();
    showCurrent();
    poll();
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
   * here. A reply for a ticket the reader has left is dropped.
   */
  async function loadTickets(mark) {
    if (state.section !== 'tickets') return null;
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
   * else said above the tickets. The held mark is dropped, so the next
   * poll reads again though the host has not moved, and it comes as a
   * frame's hint would bring it, since no frame says the host is free
   * again. A reply over the cap (`too_large`) would be refused again,
   * so its mark is held until the host moves.
   */
  async function ticketsFailed(error, mark, open) {
    state.ticketsHeld = null;
    if (!(error instanceof HttpError) || error.status === 401) return failed(error);
    $('tickets-status').textContent = error.message;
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

  async function poll() {
    // A visibility change calls this while a timer is still pending;
    // clearing it here keeps to one polling chain.
    if (state.timer) clearTimeout(state.timer);
    state.timer = null;
    if (document.visibilityState === 'visible' && state.me) {
      state.polledAt = Date.now();
      state.polling = true;
      state.hinted = false;
      try {
        await serial(pollOnce);
      } finally {
        state.polling = false;
      }
    }
    if (state.me) schedule();
  }

  /**
   * One poll's reads, in the queue. In the Tickets section the list is
   * not read: `/waiting` alone, then the tickets when its mark moved.
   * Elsewhere the list is read when the mark moved, and in the Pins
   * section the pins after it.
   * The mark is taken from `/waiting`, read before the tickets, since a
   * ticket reply's own revision can be newer than what it carries.
   */
  async function pollOnce() {
    try {
      const reply = await call(API.waiting);
      if (state.section === 'tickets') {
        // An answer takes down "Can't reach the host", moved or not.
        showCurrent();
        const mark = { epoch: reply.epoch, revision: reply.revision };
        if (ticketsStale(state.ticketsHeld, mark, state.ticket)) await loadTickets(mark);
        return null;
      }
      if (!sameMark(state.listMark, reply)) {
        await loadList();
      } else {
        // Nothing changed, but an earlier failed poll may have put up
        // "Can't reach the host"; the answer just now takes it down.
        showCurrent();
        // A run's log grows and its end lands without moving the
        // list, so an open command or service reads its runs again.
        const open = state.open && state.sessions[state.open];
        if (open && hasRuns(open)) await loadRuns(state.open, open, { tick: true });
      }
      // After the list, which the pins are filtered by: a reload that
      // failed leaves them for the poll whose reload succeeds.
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
      // The tickets are read by the poll alone; the list ignores them.
      if (state.section === 'tickets') {
        if (frame.type === 'resync_required' || ticketsOnly(frame)) hint();
      } else if (!ticketsOnly(frame)) {
        refreshList();
      }
    };
    socket.onclose = () => {
      state.socket = null;
      state.pollMs = POLL_FAST_MS;
      if (state.section === 'tickets') {
        hint();
      } else {
        refreshList();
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
