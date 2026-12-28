'use strict';
const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------- time
const clock = new Intl.DateTimeFormat(LOCALE, { hour: '2-digit', minute: '2-digit' });
const day = new Intl.DateTimeFormat(LOCALE, { day: 'numeric', month: 'short' });
const full = new Intl.DateTimeFormat(LOCALE, { dateStyle: 'long', timeStyle: 'short' });
const tenth = new Intl.NumberFormat(LOCALE, { minimumFractionDigits: 1, maximumFractionDigits: 1 });

function when(d) {
  return d.toDateString() === new Date().toDateString() ? clock.format(d) : day.format(d) + ', ' + clock.format(d);
}
function ago(d) {
  const min = Math.floor((Date.now() - d) / 60000);
  if (min < 1) return T('now');
  if (min < 60) return T('{n} min', { n: min });
  return d.toDateString() === new Date().toDateString() ? clock.format(d) : day.format(d);
}
function paintTimes(root) {
  for (const t of root.querySelectorAll('time')) {
    const d = new Date((t.dataset.at || t.dataset.ago) * 1000);
    t.dateTime = d.toISOString();
    t.title = full.format(d);
    t.textContent = t.dataset.at ? when(d) : ago(d);
    t.parentElement.classList.toggle('dated', t.textContent.length > 5);
  }
}
/** When steps were updated; after a long silence nothing turns any more. */
function paintFresh(root) {
  for (const s of root.querySelectorAll('[data-fresh]')) {
    s.textContent = T(', updated {time}', { time: when(new Date(s.dataset.fresh * 1000)) });
    s.closest('.progress').classList.toggle('stale', Date.now() / 1000 - s.dataset.fresh > 600);
  }
}
paintTimes(document);
paintFresh(document);
setInterval(() => { if ($('side')) paintTimes($('side')); paintFresh(document); }, 30000);

// ------------------------------------------------- language and theme
/** The browser's own bars take the colour of the page's edge. */
function paintBars() {
  const bg = getComputedStyle(document.querySelector('.side') || document.body).backgroundColor;
  document.querySelector('meta[name=theme-color]').content = bg;
}
paintBars();
matchMedia('(prefers-color-scheme: dark)').addEventListener('change', paintBars);
document.addEventListener('change', (e) => {
  const { keep } = e.target.dataset;
  if (!keep) return;
  // The server reads these when it makes a page; a year is plenty.
  document.cookie = `${keep}=${e.target.value}; Path=/; Max-Age=31536000; SameSite=Lax`;
  if (keep.endsWith('lang')) return location.reload();
  document.documentElement.dataset.theme = e.target.value;
  paintBars();
});

// ------------------------------------------------------------- dialogs
let pending = null;
let stream = null;
document.addEventListener('click', (e) => {
  const open = e.target.closest('[data-open]');
  // The names in the header open the list only where there is no room for them.
  if (open && (open.tagName === 'BUTTON' || matchMedia('(max-width: 760px)').matches)) return $(open.dataset.open).showModal();
  // A click on the dialog element itself is a click on its backdrop.
  if (e.target.closest('[data-close]') || e.target.tagName === 'DIALOG') return e.target.closest('dialog').close();
  const copy = e.target.closest('[data-copy]');
  if (copy) copyText($(copy.dataset.copy), copy);
});
/** Asks for a yes; then submits the form or calls the function. */
function ask(title, text, ok, what) {
  pending = what;
  $('confirm-title').textContent = title;
  $('confirm-text').textContent = text;
  $('confirm-ok').textContent = ok;
  $('confirm').showModal();
}
document.addEventListener('submit', (e) => {
  const f = e.target;
  if (!f.dataset.confirm) return;
  e.preventDefault();
  ask(f.dataset.confirm, f.dataset.text, f.dataset.ok, f);
});
$('confirm-ok')?.addEventListener('click', () => {
  // Something other than a form: see ask().
  if (typeof pending === 'function') { $('confirm').close(); return pending(); }
  $('confirm-ok').disabled = true;
  // The answer to the form decides where to go next, not the live stream.
  stream?.close();
  // The live stream may have redrawn the list the form was in.
  if (!pending.isConnected) { pending.hidden = true; document.body.append(pending); }
  pending.submit();
});
document.querySelector('dialog[data-show]')?.showModal();
if (location.hash === '#manage') {
  $('manage')?.showModal();
  history.replaceState(null, '', location.pathname);
}

async function copyText(el, btn) {
  let ok = false;
  try {
    await navigator.clipboard.writeText(el.textContent.trim());
    ok = true;
  } catch {
    // Browsers hide the clipboard API on plain http, which is how an office
    // server is usually opened. Select the text and use the old command.
    const sel = getSelection();
    sel.selectAllChildren(el);
    ok = document.execCommand('copy');
    if (ok) sel.removeAllRanges();
  }
  const label = btn.dataset.label ||= btn.textContent;
  btn.textContent = ok ? T('Copied') : T('The text is selected, copy it');
  clearTimeout(btn.timer);
  btn.timer = setTimeout(() => { btn.textContent = label; }, 2500);
}

/** Whatever must be usable above an open dialog has to be inside of it. */
const front = () => [...document.querySelectorAll('dialog[open]')].pop() || document.body;

/** Puts text on the clipboard; tells whether it worked. */
async function toClipboard(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    // The same as above: plain http has only the old command.
    const area = document.createElement('textarea');
    area.value = text;
    area.className = 'sr';
    area.readOnly = true;
    const back = document.activeElement;
    front().append(area);
    area.select();
    const ok = document.execCommand('copy');
    area.remove();
    back?.focus({ preventScroll: true });
    return ok;
  }
}
/** A line at the bottom that goes away by itself. */
function tell(text) {
  document.querySelector('.said')?.remove();
  const p = document.createElement('p');
  p.className = 'said';
  p.setAttribute('role', 'status');
  front().append(p);
  p.textContent = text;
  setTimeout(() => p.remove(), 3500);
}

// ---------------------------------------------------------------- feed
const scroller = $('scroll');
const feed = $('feed');
const jump = $('jump');
const title = document.title;
let unseen = 0;

const atEnd = () => scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 80;
/** The last message is in view and new ones should stay there too. */
let following = true;
/** Questions with something filled in. */
const inHand = () => feed && [...feed.querySelectorAll('.ask[data-live]')].some((f) => f.querySelector(':checked')
  || [...f.querySelectorAll('textarea, [type=text]')].some((t) => t.value));
/** Somebody is busy inside of a message. */
const held = () => inHand() || Boolean(document.activeElement?.matches('#feed :is(input, select, textarea)'));
const toEnd = () => { scroller.scrollTop = scroller.scrollHeight; jump.hidden = following = true; };
/** Several messages in a row from one author to the same agents are a group. */
function group() {
  let before = null;
  for (const li of feed.children) {
    const who = li.querySelector('.who')?.textContent ?? null;
    li.classList.toggle('next', who !== null && who === before);
    before = who;
  }
}

/** The end of the chat, or the beginning of long questions that stand there. */
function toLast() {
  toEnd();
  const li = feed.lastElementChild;
  if (!li?.querySelector('.ask[data-live]') || li.offsetHeight < scroller.clientHeight - 16) return;
  scroller.scrollTop += li.getBoundingClientRect().top - scroller.getBoundingClientRect().top - 10;
  following = false;
}

function fragment(html) {
  const t = document.createElement('template');
  t.innerHTML = html;
  paintTimes(t.content);
  paintFresh(t.content);
  return t.content;
}

// Taken now: showing the message changes the address.
const cameFromSearch = new URLSearchParams(location.search).has('at');
/** Shows a message instead of the end of the chat. */
function goTo(id) {
  const li = $(id);
  if (!li) return false;
  following = false;
  jump.hidden = false;
  jump.textContent = T('To the latest ↓');
  // The address marks it, see :target in the styles.
  if (location.hash === '#' + id) history.replaceState(null, '', location.pathname + '#');
  location.replace('#' + id);
  li.scrollIntoView({ block: 'center' });
  return true;
}
if (scroller) {
  group();
  show.all(feed.children);
  show.onGrow(() => { if (following && !held()) toLast(); });
  toLast();
  if (/^#m\d+$/.test(location.hash)) goTo(location.hash.slice(1));
  document.fonts?.ready.then(() => following && toLast());
  jump.addEventListener('click', toEnd);
  scroller.addEventListener('scroll', () => {
    // While the feed slides, its height is not the real one.
    if (feed.getAnimations().length) return;
    following = atEnd();
    if (following) jump.hidden = true;
  }, { passive: true });
  // A wide picture on a narrow screen is lower than the usual height.
  const trim = (img) => {
    img.style.maxHeight = '';
    if (img.naturalWidth) img.style.maxHeight = Math.ceil(img.clientWidth * img.naturalHeight / img.naturalWidth) + 'px';
  };
  const trimAll = () => { for (const img of feed.querySelectorAll('.shot img')) trim(img); };
  trimAll();
  addEventListener('resize', trimAll);
  feed.addEventListener('load', (e) => { trim(e.target); if (following) toEnd(); }, true);
  // Keep the last message in view when the phone keyboard opens.
  new ResizeObserver(() => { if (following) toEnd(); }).observe(scroller);
}
document.addEventListener('visibilitychange', () => {
  if (!document.hidden && !notify) { unseen = 0; document.title = title; }
});

$('older')?.addEventListener('click', async (e) => {
  const btn = e.currentTarget;
  btn.disabled = true;
  try {
    const res = await fetch(btn.dataset.url + '?before=' + btn.dataset.before);
    if (!res.ok) throw new Error(res.status);
    const { html, older } = await res.json();
    const from = scroller.scrollHeight - scroller.scrollTop;
    const add = fragment(html);
    const list = [...add.children];
    feed.prepend(add);
    group();
    show.all(list);
    if (older) btn.dataset.before = older; else btn.remove();
    scroller.scrollTop = scroller.scrollHeight - from;
  } catch {
    btn.textContent = T('Did not load. Try again');
  }
  btn.disabled = false;
});

// ------------------------------------------------------- notifications
/** Sounds, unread counts and notices; only on the owner's pages. */
const notify = $('prefs') && (() => {
  const form = $('prefs-form').elements;
  const here = /^\/chat\/c\/(\w+)/.exec(location.pathname)?.[1];
  const FOREVER = 8.64e15;
  // Storage may be switched off in the browser; then nothing is remembered.
  const load = (key, or) => { try { return JSON.parse(localStorage.getItem('agentlink.' + key)) ?? or; } catch { return or; } };
  const save = (key, v) => { try { localStorage.setItem('agentlink.' + key, JSON.stringify(v)); } catch { /* see above */ } };

  const DEFAULTS = { sound: true, tone: 'drop', volume: 60, screen: false, what: 'all', moves: false, lost: false };
  let prefs = { ...DEFAULTS, ...load('prefs', {}) };
  let mutes = load('mutes', {});
  const muted = (room) => mutes[room] > Date.now();

  // ---- sound: a few notes, [pitch, start, length], so there are no files to load
  const TONES = {
    drop: [[880, 0, .09], [1320, .07, .16]],
    bell: [[1568, 0, .5], [2349, .02, .4]],
    knock: [[190, 0, .07], [190, .12, .07]],
    chord: [[523, 0, .3], [659, .08, .3], [784, .16, .4]],
  };
  let audio;
  let rang = 0;
  async function ring() {
    if (!prefs.sound || Date.now() - rang < 1000) return;
    rang = Date.now();
    try {
      audio ||= new AudioContext();
      // Browsers keep a page silent until somebody has clicked on it.
      if (audio.state !== 'running') await Promise.race([audio.resume(), new Promise((r) => setTimeout(r, 300))]);
      if (audio.state !== 'running') return;
      for (const [pitch, at, long] of TONES[prefs.tone] || TONES.drop) {
        const t = audio.currentTime + at;
        const osc = audio.createOscillator();
        const gain = audio.createGain();
        osc.type = prefs.tone === 'knock' ? 'triangle' : 'sine';
        osc.frequency.value = pitch;
        gain.gain.setValueAtTime(0, t);
        gain.gain.linearRampToValueAtTime(prefs.volume / 200, t + .008);
        gain.gain.exponentialRampToValueAtTime(.0001, t + long);
        osc.connect(gain).connect(audio.destination);
        osc.start(t);
        osc.stop(t + long + .05);
      }
    } catch { /* no sound device */ }
  }
  for (const type of ['pointerdown', 'keydown']) {
    addEventListener(type, () => { try { (audio ||= new AudioContext()).resume(); } catch { /* same */ } }, { once: true });
  }

  // ---- which chat is being looked at, shared by all tabs of this browser
  const looking = () => !document.hidden && document.hasFocus();
  // Of several tabs one speaks for all: the last that was looked at, or any
  // other once it is closed or silent (hidden tabs may wake once a minute).
  const tab = Math.random();
  const leads = () => { const l = load('lead', {}); return l.tab === tab || !(Date.now() - l.at < 150e3); };
  let closed = false; // a page being closed still gets a visibilitychange
  function beat() {
    if (closed) return;
    if (looking()) save('view', { room: here || '', at: Date.now() });
    if (looking() || leads()) save('lead', { tab, at: Date.now() });
  }
  function gone() { if (load('view', {}).room === (here || '')) save('view', {}); }
  const watched = () => { const v = load('view', {}); return Date.now() - v.at < 8000 ? v.room : null; };
  setInterval(beat, 4000);
  addEventListener('blur', gone);
  addEventListener('pagehide', () => { gone(); if (leads()) save('lead', {}); closed = true; });
  addEventListener('pageshow', () => { closed = false; beat(); });

  // ---- unread counts
  let marked = 0;
  function read() {
    if (!here || !looking()) return;
    const last = Number(feed?.lastElementChild?.dataset.id || 0);
    if (last <= marked) return;
    const before = marked;
    marked = last;
    fetch(`/chat/c/${here}/read`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ last }) })
      .catch(() => { marked = before; });
  }
  function side() {
    let total = 0;
    for (const a of document.querySelectorAll('#side a')) {
      const room = a.pathname.split('/')[3];
      const count = a.querySelector('.count');
      a.classList.toggle('muted', muted(room));
      if (count) {
        count.hidden = room === here && looking();
        if (!count.hidden && !muted(room)) total += Number(count.textContent);
      }
    }
    document.title = (total ? `(${total}) ` : '') + title;

    // A folded group tells how much there is to read inside.
    const folded = load('folded', []);
    for (const b of document.querySelectorAll('#side .group')) {
      const list = b.parentElement.nextElementSibling;
      const open = !folded.includes(b.dataset.group);
      b.setAttribute('aria-expanded', open);
      list.hidden = !open;
      const unread = open ? 0 : [...list.querySelectorAll('a:not(.muted) .count:not([hidden])')].reduce((n, c) => n + Number(c.textContent), 0);
      b.lastElementChild.className = unread ? 'count' : '';
      b.lastElementChild.textContent = unread || list.childElementCount;
    }
    // The chat on the page may have been moved, here or on another device.
    if ($('in-group')) {
      const group = document.querySelector('#side li:has([aria-current])')?.parentElement.previousElementSibling.querySelector('[data-group]');
      const name = group && group.dataset.group !== '0' ? group.dataset.name : '';
      $('in-group').textContent = name;
      $('its-group').textContent = name || T('none');
    }
  }
  function fold(id) {
    const folded = load('folded', []);
    save('folded', folded.includes(id) ? folded.filter((x) => x !== id) : [...folded, id]);
    side();
  }
  document.addEventListener('click', (e) => { const b = e.target.closest('.group'); if (b) fold(b.dataset.group); });
  for (const [target, type] of [[window, 'focus'], [document, 'visibilitychange']]) {
    target.addEventListener(type, () => { beat(); read(); side(); });
  }

  // ---- what to do with news
  // The page knows everything up to its own mark. A higher number left in the
  // storage belongs to a server that has been set up anew.
  const mark = Number(new URL(document.body.dataset.events, location.href).searchParams.get('news') || 0);
  if (load('rung', 0) > mark) save('rung', mark);
  let shown = mark;
  const wanted = (n) => !muted(n.room) && (n.kind === 'request' || (n.kind === 'system' ? prefs.moves : n.kind === 'presence' ? prefs.lost : prefs.what === 'all' || n.to_me));
  const label = (n) => (!['agent', 'human'].includes(n.kind) ? '' : n.from + (n.to_me ? ' → ' + T('you') : ''));

  function news(list) {
    // A dropped connection starts again from the page's mark.
    const mine = list.filter((n) => n.id > shown && wanted(n));
    shown = Math.max(shown, ...list.map((n) => n.id));
    if (looking()) {
      const other = mine.filter((n) => n.room !== here).pop();
      if (other) toast(other);
    }
    if (!leads()) return;
    const rung = load('rung', 0);
    const room = watched();
    const loud = mine.filter((n) => n.id > rung && n.room !== room);
    if (list.at(-1).id > rung) save('rung', list.at(-1).id);
    if (!loud.length) return;
    ring();
    if (room === null) loud.slice(-3).forEach(onScreen);
  }

  let toastTimer;
  function toast(n) {
    const el = $('toast');
    const parts = [['b', label(n)], ['small', n.room_name], ['p', n.text || T('File')]].filter(([, t]) => t);
    el.replaceChildren(...parts.flatMap(([tag, text]) => {
      const x = document.createElement(tag);
      x.textContent = text;
      return [x, ' '];
    }));
    el.href = '/chat/c/' + n.room;
    el.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => { el.hidden = true; }, 6000);
  }

  // ---- notices of the operating system
  const possible = isSecureContext && 'Notification' in window;
  function onScreen(n) {
    if (!prefs.screen || !possible || Notification.permission !== 'granted') return;
    try {
      const note = new Notification([label(n), n.room_name].filter(Boolean).join(' · '), {
        body: n.text || T('File'), tag: n.room, renotify: true, silent: true, icon: '/static/icon.svg',
      });
      note.onclick = () => { window.focus(); note.close(); if (n.room !== here) location.href = '/chat/c/' + n.room; };
    } catch { /* phones allow them only to installed apps */ }
  }

  // ---- settings
  function fill() {
    for (const [k, v] of Object.entries(prefs)) {
      if (typeof v === 'boolean') form[k].checked = v; else form[k].value = v;
    }
    $('tones').disabled = !prefs.sound;
    const denied = possible && Notification.permission === 'denied';
    form.screen.disabled = !possible || denied;
    form.screen.checked = prefs.screen && possible && Notification.permission === 'granted';
    $('screen-note').textContent = !possible
      ? T('Browsers allow them only on HTTPS sites. The sound works without them while the tab is open.')
      : denied ? T('Blocked for this site in the browser settings.') : T('When the agentlink tab is not open');
  }
  $('prefs-form').addEventListener('change', async (e) => {
    const { name, type, checked, value } = e.target;
    prefs[name] = type === 'checkbox' ? checked : type === 'range' ? Number(value) : value;
    if (name === 'screen' && checked) prefs.screen = await Notification.requestPermission() === 'granted';
    save('prefs', prefs);
    fill();
    if (['sound', 'tone', 'volume'].includes(name)) { rang = 0; ring(); }
  });

  // ---- one chat without sound
  const bell = $('bell');
  const menu = $('mute');
  function drawBell() {
    if (!bell) return;
    const off = muted(here);
    bell.innerHTML = '<svg viewBox="0 0 24 24" width="22" height="22" aria-hidden="true"><path d="' + (off
      ? 'M8 5.500A6 6 0 0118 9c0 3 .600 5 1.200 6M16 16H3.500S6 15 6 9M10 20a2.200 2.200 0 004 0M3 3l18 18'
      : 'M6 9a6 6 0 0112 0c0 6 2.500 7 2.500 7h-17S6 15 6 9M10 20a2.200 2.200 0 004 0') + '"/></svg>';
    bell.title = off ? T('Unmute this chat') : T('Sound of this chat');
    bell.setAttribute('aria-label', bell.title);
  }
  function setMute(until, room = here) {
    mutes = Object.fromEntries(Object.entries({ ...mutes, [room]: until }).filter(([, t]) => t > Date.now()));
    save('mutes', mutes);
    drawBell();
    side();
  }
  const openMenu = (open) => { if (menu) { menu.hidden = !open; bell.setAttribute('aria-expanded', open); } };
  bell?.addEventListener('click', () => {
    if (muted(here)) return setMute(0);
    openMenu(menu.hidden);
    if (!menu.hidden) menu.firstElementChild.focus();
  });
  menu?.addEventListener('click', (e) => {
    const how = e.target.closest('[data-mute]')?.dataset.mute;
    if (!how) return;
    const morning = new Date();
    morning.setDate(morning.getDate() + 1);
    morning.setHours(8, 0, 0, 0);
    setMute({ hour: Date.now() + 3600e3, day: morning.getTime(), always: FOREVER }[how]);
    openMenu(false);
    bell.focus();
  });
  document.addEventListener('click', (e) => { if (!e.target.closest('#mute, #bell')) openMenu(false); });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && menu && !menu.hidden) { openMenu(false); bell.focus(); }
  });

  // Another tab changed something, or a mute has run out.
  const again = () => { prefs = { ...DEFAULTS, ...load('prefs', {}) }; mutes = load('mutes', {}); fill(); drawBell(); side(); };
  addEventListener('storage', (e) => { if (/^agentlink\.(prefs|mutes|folded)$/.test(e.key)) again(); });
  setInterval(() => { drawBell(); side(); }, 60000);

  fill();
  drawBell();
  beat();
  read();
  side();
  const mute = (room, off) => setMute(off ? FOREVER : 0, room);
  return { news, read, side, muted, mute };
})();

// ----------------------------------------------------------- questions
/** Closes answered questions and tells which agents still wait. */
const asks = feed && (() => {
  const bar = $('waiting');
  function settle(form) {
    const note = form.parentElement.querySelector('.asked');
    note.textContent = note.dataset.done;
    note.classList.add('done');
    note.hidden = false;
    form.remove();
  }
  function paint({ open, waiting }) {
    for (const form of feed.querySelectorAll('.ask')) {
      if (!open.includes(Number(form.closest('.msg').dataset.id))) settle(form);
    }
    if (following) toLast();
    if (!bar) return;
    bar.hidden = !waiting.length;
    if (!waiting.length) return;
    const names = new Set(waiting.map((w) => w.name));
    const text = document.createElement('span');
    text.textContent = names.size === 1 ? T('{name} waits for an answer', { name: waiting[0].name }) : T('Agents waiting for an answer: {n}', { n: names.size });
    const show = document.createElement('u');
    show.textContent = T('Show');
    bar.replaceChildren(text, show);
    bar.dataset.id = waiting[0].id;
  }
  bar?.addEventListener('click', () => {
    const { id } = bar.dataset;
    const form = $('m' + id)?.querySelector('.ask');
    if (!form) { location.href = `${location.pathname}?at=${id}#m${id}`; return; }
    scroller.scrollTop += form.parentElement.getBoundingClientRect().top - scroller.getBoundingClientRect().top - 10;
    form.querySelector('input, textarea').focus({ preventScroll: true });
  });

  const say = (el, text) => { el.textContent = text; el.hidden = !text; };
  feed.addEventListener('input', (e) => {
    const q = e.target.closest('.q');
    if (!q) return;
    say(q.querySelector('.error'), '');
    if (e.target.value === 'other' && e.target.checked) q.querySelector('[type=text]').focus();
  });
  feed.addEventListener('submit', async (e) => {
    e.preventDefault();
    const form = e.target;
    const button = form.querySelector('.btn');
    if (button.disabled) return;
    let wrong = null;
    const answers = [...form.querySelectorAll('.q')].map((q) => {
      const own = q.querySelector('[value=other]');
      const field = q.querySelector('textarea, [type=text]');
      const other = field && (!own || own.checked) ? field.value.trim() : '';
      const picked = [...q.querySelectorAll(':checked')].filter((i) => i !== own).map((i) => Number(i.value));
      let text = '';
      if (own?.checked && !other) text = T('Write your own answer');
      else if (!picked.length && !other && !('optional' in q.dataset)) {
        text = !q.querySelector('label') ? T('Write an answer') : q.querySelector('[type=checkbox]') ? T('Pick at least one') : T('Pick one');
      }
      say(q.querySelector('.error'), text);
      if (text) wrong ||= own?.checked || !q.querySelector('label') ? field : q.querySelector('input');
      return { picked, other };
    });
    if (wrong) { wrong.focus({ preventScroll: true }); wrong.closest('.q').scrollIntoView({ block: 'nearest' }); return; }
    const failed = form.querySelector('.failed');
    say(failed, '');
    button.disabled = true;
    try {
      const res = await fetch($('composer').action, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ reply_to: Number(form.closest('.msg').dataset.id), answers }),
      });
      if (res.status === 401) return location.reload();
      if (res.status === 409) tell(T('These questions have already been answered'));
      else if (!res.ok) throw new Error(res.status);
      if (form.isConnected) settle(form);
      toEnd();
    } catch {
      say(failed, T('The answer was not sent. Check the connection and try again.'));
      button.disabled = false;
    }
  });
  if (bar) paint(JSON.parse(bar.dataset.asks));
  return paint;
})();

// --------------------------------------------------------- live stream
let last = 0;
let offlineTimer;
/** Loads the page of an updated server, but not under somebody's hands. */
function renew() {
  const busy = $('composer')?.elements.text.value || $('uploads')?.childElementCount
    || held() || document.querySelector('dialog[open]') || (scroller && !following);
  if (busy) setTimeout(renew, 3000); else location.reload();
}
const still = matchMedia('(prefers-reduced-motion: reduce)');
/** What was there before moves up instead of jumping. */
function slide(by) {
  const room = scroller.scrollHeight - scroller.clientHeight;
  by = Math.min(by, room);
  if (by > 0 && !still.matches) feed.animate([{ transform: `translateY(${by}px)` }, { transform: 'none' }], { duration: 220, easing: 'ease-out' });
}
function connect() {
  const url = new URL(document.body.dataset.events, location.href);
  if (last) url.searchParams.set('after', last);
  const es = stream = new EventSource(url);
  const on = (name, fn) => es.addEventListener(name, (e) => fn(JSON.parse(e.data).html, e));

  es.onopen = () => {
    clearTimeout(offlineTimer);
    offlineTimer = null;
    if ($('offline')) $('offline').hidden = true;
  };
  es.onerror = () => {
    offlineTimer ||= setTimeout(() => { if ($('offline')) $('offline').hidden = false; }, 3000);
    // The browser retries dropped connections itself, but gives up on refusals.
    if (es.readyState === EventSource.CLOSED) setTimeout(connect, 4000);
  };
  for (const part of ['side', 'lines', 'members', 'requests']) {
    on(part, (html) => {
      $(part)?.replaceChildren(fragment(html));
      if (part === 'side') notify?.side();
    });
  }
  on('working', (html) => {
    $('working')?.replaceChildren(fragment(html));
    if (following && !held()) toLast();
  });
  // Allowed to write, or not any more: the page looks different then.
  on('standing', (now) => { if (now !== document.body.dataset.standing) { es.close(); location.reload(); } });
  on('line', (text) => { for (const id of ['line-manage', 'line-empty']) if ($(id)) $(id).textContent = text; });
  on('changed', (html) => {
    for (const li of [...fragment(html).children]) {
      $(li.id)?.querySelector('.progress')?.replaceWith(li.querySelector('.progress'));
    }
    if (following && !held()) toLast();
  });
  on('asks', (json) => asks?.(JSON.parse(json)));
  on('messages', (html, e) => {
    last = Number(e.lastEventId);
    const add = fragment(html);
    for (const li of [...add.children]) if (feed.querySelector(`[data-id="${li.dataset.id}"]`)) li.remove();
    const count = add.querySelectorAll('.msg').length;
    $('empty')?.remove();
    const lively = !document.hidden && add.childElementCount <= 5;
    if (lively) for (const li of add.children) li.classList.add('new');
    const height = feed.offsetHeight;
    const list = [...add.children];
    feed.append(add);
    show.all(list);
    // The latest about an agent that comes and goes is enough.
    for (const li of feed.querySelectorAll('.new[data-about], [data-about]:last-child')) {
      let old = li.previousElementSibling;
      while (old?.dataset.about) {
        const next = old.previousElementSibling;
        if (old.dataset.about === li.dataset.about) old.remove();
        old = next;
      }
    }
    group();
    // Half-filled questions do not run away from under the hand.
    if (following && !held()) {
      toLast();
      if (lively) slide(feed.offsetHeight - height);
    } else if (count) {
      jump.hidden = false;
      jump.textContent = T('New messages ↓');
    }
    if (notify) notify.read();
    else if (document.hidden && count) document.title = `(${unseen += count}) ${title}`;
  });
  es.addEventListener('news', (e) => notify?.news(JSON.parse(e.data)));
  es.addEventListener('version', (e) => {
    const mine = new URL(document.querySelector('script[src*="app.js"]').src).searchParams.get('v');
    if (e.data !== mine) renew();
  });
  on('reload', () => { es.close(); location.reload(); });
  addEventListener('pagehide', () => es.close(), { once: true });
}
// The answer to a form that went wrong: a reload must not send it again.
if (/^\/chat\/w\/\w+\/ask$/.test(location.pathname)) history.replaceState(null, '', location.pathname.slice(0, -4));
if (document.body.dataset.events) {
  connect();
  // A page restored by the Back button comes back with its stream closed.
  addEventListener('pageshow', (e) => { if (e.persisted) location.reload(); });
}

// -------------------------------------------- people who want to write
document.addEventListener('submit', async (e) => {
  const form = e.target;
  if (!form.matches('.knock')) return;
  e.preventDefault();
  const allow = e.submitter?.value ?? '0';
  const buttons = form.querySelectorAll('button');
  for (const b of buttons) b.disabled = true;
  const res = await fetch(form.action, { method: 'POST', body: new URLSearchParams({ request: form.elements.request.value, allow }) }).catch(() => null);
  if (res?.ok) return form.remove();
  tell({ 404: T('This request is no longer valid'), 409: T('Somebody else has taken the name. Your colleague has to choose another') }[res?.status] || T('Did not work. Check the connection and try again'));
  if (res?.status === 404) form.remove();
  for (const b of buttons) b.disabled = false;
});
/** A code that lets the phone of the same person in. */
$('to-phone') && (() => {
  const win = $('phone');
  const box = win.querySelector('.qr');
  const renew = win.querySelector('[data-renew]');
  let timer;
  function over(text) { box.textContent = text; renew.hidden = false; }
  async function draw() {
    clearTimeout(timer);
    renew.hidden = true;
    box.textContent = T('Preparing the code…');
    try {
      const res = await fetch($('composer').action.replace(/send$/, 'phone'), { method: 'POST' });
      if (!res.ok) throw new Error(res.status);
      const { svg, seconds } = await res.json();
      box.innerHTML = svg;
      timer = setTimeout(over, seconds * 1000, T('Two minutes are over, the code does not work any more.'));
    } catch { over(T('Did not work. Check the connection and try again.')); }
  }
  $('to-phone').addEventListener('click', () => { $('manage').close(); win.showModal(); draw(); });
  renew.addEventListener('click', draw);
  win.addEventListener('close', () => { clearTimeout(timer); box.replaceChildren(); });
})();

// ------------------------------------------------------------ pictures
const viewer = $('viewer');
if (viewer) {
  const stage = viewer.querySelector('.stage');
  const img = stage.querySelector('img');
  let shot;
  const shots = () => [...feed.querySelectorAll('.shot')];

  function show(a) {
    shot = a;
    const small = a.querySelector('img');
    const li = a.closest('.msg');
    const all = shots();
    stage.className = 'stage';
    img.src = small.src;
    img.alt = viewer.querySelector('header b').textContent = small.alt;
    viewer.querySelector('header span').textContent = li.querySelector('.who b').textContent + ', ' + li.querySelector('time').textContent;
    Object.assign(viewer.querySelector('header a'), { href: small.src, download: small.alt });
    viewer.querySelector('footer').textContent = all.length > 1 ? T('{n} of {all}', { n: all.indexOf(a) + 1, all: all.length }) : '';
    for (const b of viewer.querySelectorAll('.step')) b.hidden = all.length < 2;
    fit();
  }
  // Only a picture that had to be made smaller has something more to show.
  function fit() {
    if (!stage.classList.contains('full')) stage.classList.toggle('big', img.naturalWidth > img.clientWidth + 1);
  }
  const step = (by) => {
    const all = shots();
    if (all.length > 1) show(all[(all.indexOf(shot) + by + all.length) % all.length]);
  };
  img.addEventListener('load', fit);
  addEventListener('resize', fit);

  feed.addEventListener('click', async (e) => {
    const a = e.target.closest('.shot');
    if (!a || e.ctrlKey || e.metaKey || e.shiftKey) return;
    e.preventDefault();
    show(a);
    viewer.showModal();
    try { await img.decode(); } catch { return; }
    fit();
    if (still.matches) return;
    const from = a.getBoundingClientRect();
    const to = img.getBoundingClientRect();
    if (!to.width) return;
    const x = from.x + from.width / 2 - to.x - to.width / 2;
    const y = from.y + from.height / 2 - to.y - to.height / 2;
    img.animate([{ transform: `translate(${x}px, ${y}px) scale(${from.width / to.width})` }, { transform: 'none' }], { duration: 220, easing: 'cubic-bezier(.2, .8, .3, 1)' });
  });
  viewer.addEventListener('click', (e) => {
    const by = e.target.closest('[data-step]')?.dataset.step;
    if (by) step(Number(by));
    else if (e.target === stage) viewer.close();
    else if (e.target === img && stage.classList.contains('full')) { stage.classList.remove('full'); fit(); }
    else if (e.target === img && stage.classList.contains('big')) {
      // Keep the point that was clicked under the pointer.
      const r = img.getBoundingClientRect();
      const [x, y] = [(e.clientX - r.x) / r.width, (e.clientY - r.y) / r.height];
      stage.classList.add('full');
      const s = stage.getBoundingClientRect();
      stage.scrollTo(x * img.offsetWidth - (e.clientX - s.x), y * img.offsetHeight - (e.clientY - s.y));
    }
  });
  viewer.addEventListener('keydown', (e) => {
    if (stage.classList.contains('full')) return;
    if (e.key === 'ArrowRight') step(1);
    if (e.key === 'ArrowLeft') step(-1);
  });
  viewer.addEventListener('close', () => { stage.className = 'stage'; img.removeAttribute('src'); });

  // A finger to the side turns the page, down puts the picture away.
  let start = null;
  stage.addEventListener('touchstart', (e) => {
    const free = e.touches.length === 1 && !stage.classList.contains('full') && !(visualViewport?.scale > 1.01);
    start = free ? e.touches[0] : null;
  }, { passive: true });
  stage.addEventListener('touchend', (e) => {
    if (!start) return;
    const x = e.changedTouches[0].clientX - start.clientX;
    const y = e.changedTouches[0].clientY - start.clientY;
    start = null;
    if (Math.abs(x) > 50 && Math.abs(x) > Math.abs(y) * 1.5) step(x < 0 ? 1 : -1);
    else if (y > 90 && y > Math.abs(x) * 1.5) viewer.close();
  });
}

// -------------------------------------------------------------- search
$('find') && (() => {
  const box = $('find').elements.q;
  const found = $('found');
  const KEY = 'agentlink.find';
  const keep = (q) => { try { sessionStorage.setItem(KEY, q); } catch { /* then it is not kept */ } };
  const kept = () => { try { return sessionStorage.getItem(KEY) || ''; } catch { return ''; } };
  let timer;
  let asked = 0;

  /** The words in the open chat; browsers that cannot do it only miss the colour. */
  function mark(q) {
    if (!feed || !window.Highlight) return;
    const fold = (t) => t.toLowerCase().replaceAll('ё', 'е');
    const ranges = [];
    q = fold(q);
    if (q.length > 1) {
      const walk = document.createTreeWalker(feed, NodeFilter.SHOW_TEXT, (n) => (n.parentElement.closest('.text') ? 1 : 2));
      while (walk.nextNode()) {
        const text = fold(walk.currentNode.data);
        for (let at = text.indexOf(q); at >= 0; at = text.indexOf(q, at + q.length)) {
          if (at + q.length > walk.currentNode.length) break;
          const range = new Range();
          range.setStart(walk.currentNode, at);
          range.setEnd(walk.currentNode, at + q.length);
          ranges.push(range);
        }
      }
    }
    CSS.highlights.set('found', new Highlight(...ranges));
  }
  async function search() {
    const q = box.value.trim();
    const mine = ++asked;
    keep(q);
    mark(q);
    $('side').hidden = !!q;
    found.hidden = !q;
    if (!q) return found.replaceChildren();
    try {
      const res = await fetch('/chat/search', { method: 'POST', body: new URLSearchParams({ q }) });
      if (!res.ok) throw new Error(res.status);
      const html = await res.text();
      if (mine === asked) found.replaceChildren(fragment(html));
    } catch {
      if (mine === asked) found.replaceChildren(Object.assign(document.createElement('p'), { className: 'hint', textContent: T('The search did not answer. Check the connection and try again.') }));
    }
  }
  box.addEventListener('input', () => { clearTimeout(timer); timer = setTimeout(search, box.value ? 250 : 0); });
  $('find').addEventListener('submit', (e) => { e.preventDefault(); clearTimeout(timer); search(); });
  box.addEventListener('keydown', (e) => { if (e.key === 'Escape' && box.value) { e.preventDefault(); box.value = ''; search(); } });
  found.addEventListener('click', (e) => {
    const a = e.target.closest('a');
    if (!a || e.ctrlKey || e.metaKey || e.shiftKey) return;
    for (const x of found.querySelectorAll('[aria-current]')) x.removeAttribute('aria-current');
    a.setAttribute('aria-current', 'true');
    // Already on the page: no need to load it again.
    if (a.pathname === location.pathname && a.hash && goTo(a.hash.slice(1))) e.preventDefault();
  });
  // The results stay while one goes through them.
  const back = performance.getEntriesByType('navigation')[0]?.type === 'back_forward';
  if (kept() && (back || cameFromSearch)) { box.value = kept(); search(); } else keep('');
})();

// ---------------------------------------------------- groups and rules
/** Windows for moving a chat, naming a group and editing the rules. */
const groups = $('move') && (() => {
  const all = () => [...document.querySelectorAll('#side .group')].filter((b) => b.dataset.group !== '0')
    .map((b) => ({ id: b.dataset.group, name: b.dataset.name }));
  const FAILED = T('Did not work. Check the connection and try again.');
  const post = (url, fields) => fetch(url, { method: 'POST', body: new URLSearchParams(fields) });
  /** Shows what went wrong in the window, or closes it. */
  async function finish(dialog, res, done, texts = {}) {
    const error = dialog.querySelector('.error');
    const ok = res?.ok;
    error.hidden = ok;
    error.textContent = ok ? '' : texts[res?.status] || FAILED;
    if (ok) { dialog.close(); tell(done); }
  }

  // ---- a new chat may start in a group
  const fresh = $('new').querySelector('form').elements;
  function another() {
    const is = fresh.group.value === 'new';
    fresh.group_name.disabled = !is;
    fresh.group_name.required = is;
    fresh.group_name.parentElement.hidden = !is;
  }
  fresh.group.addEventListener('change', () => { another(); if (!fresh.group_name.disabled) fresh.group_name.focus(); });
  document.addEventListener('click', (e) => {
    if (!e.target.closest('[data-open=new]')) return;
    const was = fresh.group.value;
    fresh.group.replaceChildren(new Option(T('No group'), ''), ...all().map((g) => new Option(g.name, g.id)), new Option(T('New group…'), 'new'));
    fresh.group.value = was;
    if (fresh.group.selectedIndex < 0) fresh.group.value = '';
    another();
  });

  // ---- moving a chat, renaming a group: one window
  const win = $('move');
  const form = win.querySelector('form');
  const list = win.querySelector('.choice');
  let submit;
  function open(title, ok, label, act) {
    $('move-title').textContent = title;
    form.querySelector('.primary').textContent = ok;
    $('move-name').firstElementChild.textContent = label;
    win.querySelector('.error').hidden = true;
    submit = act;
    win.showModal();
    list.querySelector(':checked')?.focus();
  }
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const res = await submit().catch(() => ({}));
    finish(win, res.res, res.done, { 409: T('There is already a group with this name.'), 400: T('Enter a name of up to 40 characters.') });
  });
  const name = form.elements.name;
  name.addEventListener('input', () => { if (name.value && !list.hidden) list.querySelector('[value=new]').checked = true; });

  /** `url` is the address of the chat. */
  function move(url) {
    const link = [...document.querySelectorAll('#side a')].find((a) => a.pathname === url);
    const now = link?.closest('ul').previousElementSibling.querySelector('[data-group]')?.dataset.group || '0';
    list.hidden = false;
    list.replaceChildren(list.firstElementChild, ...[...all(), { id: '0', name: T('No group') }, { id: 'new', name: T('New group') }].map((g) => {
      const label = document.createElement('label');
      const radio = Object.assign(document.createElement('input'), { type: 'radio', name: 'group', value: g.id, checked: g.id === now });
      label.append(radio, g.name);
      return label;
    }));
    name.value = '';
    const pick = () => { $('move-name').hidden = form.elements.group.value !== 'new'; name.required = !$('move-name').hidden; };
    list.onchange = () => { pick(); if (name.required) name.focus(); };
    // Without any group yet there is nothing else to choose.
    if (!all().length) list.querySelector('[value=new]').checked = true;
    pick();
    open(T('Which group?'), T('Move'), T('Name of the new group'), async () => ({
      res: await post(url + '/group', { group: form.elements.group.value, name: name.value }), done: T('Chat moved'),
    }));
  }
  function rename(id, was) {
    list.hidden = true;
    list.replaceChildren(list.firstElementChild);
    $('move-name').hidden = false;
    name.required = true;
    name.value = was;
    open(T('Rename the group'), T('Save'), T('Group name'), async () => ({ res: await post(`/chat/groups/${id}/rename`, { name: name.value }), done: T('Group renamed') }));
    name.select();
  }
  const drop = (id, what) => ask(T('Delete the group “{name}”?', { name: what }), T('The chats and messages stay, just without a group. The rules of this group stop working.'), T('Delete the group'), async () => {
    const res = await post(`/chat/groups/${id}/delete`, {}).catch(() => null);
    tell(res?.ok ? T('Group deleted') : FAILED);
  });

  // ---- rules
  const sheet = $('rules');
  const texts = sheet.querySelector('form');
  const LEVELS = ['all', 'group', 'room'];
  let was = {};
  const changed = () => LEVELS.filter((k) => !texts[k].disabled && texts[k].value !== was[k]?.text);
  /** `of` is "room=…", "group=…" or empty for the rules of all chats. */
  async function rules(of) {
    let data;
    try {
      const res = await fetch('/chat/rules?' + of);
      if (!res.ok) throw new Error(res.status);
      data = await res.json();
    } catch { return tell(FAILED); }
    was = { all: { text: data.all }, group: data.group, room: data.room };
    for (const k of LEVELS) {
      const box = texts[k];
      box.disabled = !was[k];
      box.parentElement.hidden = !was[k];
      box.value = was[k]?.text ?? '';
    }
    if (data.group) texts.group.parentElement.firstElementChild.textContent = T('For the group “{name}”', data.group);
    if (data.room) texts.room.parentElement.firstElementChild.textContent = T('Only for the chat “{name}”', data.room);
    sheet.querySelector('.error').hidden = true;
    sheet.showModal();
    texts[of.startsWith('room') ? 'room' : of ? 'group' : 'all'].focus();
  }
  texts.addEventListener('submit', async (e) => {
    e.preventDefault();
    const body = {};
    for (const k of changed()) body[k] = k === 'all' ? texts.all.value : { id: was[k].id, text: texts[k].value };
    if (!Object.keys(body).length) return sheet.close();
    const res = await fetch('/chat/rules', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }).catch(() => null);
    finish(sheet, res, T('Rules saved'), { 400: T('Too long: up to 4000 characters in each field.') });
  });
  // What has been typed is not lost by a click past the window.
  const guard = (e) => {
    if (!changed().length) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    ask(T('Close without saving?'), T('The changes to the rules will be lost.'), T('Close'), () => sheet.close());
  };
  sheet.addEventListener('cancel', guard);
  sheet.addEventListener('click', (e) => { if (e.target === sheet || e.target.closest('[data-close]')) guard(e); });

  document.addEventListener('click', (e) => {
    const b = e.target.closest('[data-rules], [data-move]');
    if (!b) return;
    if ('move' in b.dataset) move(location.pathname);
    else rules(b.dataset.rules ? 'room=' + location.pathname.split('/')[3] : '');
  });
  return { move, rename, drop, rules };
})();

// ------------------------------------------------------- context menus
/** Set by the composer: starts a message to this agent. */
let address = null;
(() => {
  const ICONS = {
    reply: 'M9 7L4 12l5 5M4 12h10a6 6 0 016 6v1',
    copy: 'M9 9h11v11H9zM5 15H4V4h11v1',
    at: 'M12 8a4 4 0 100 8 4 4 0 000-8zM16 8v5a2.500 2.500 0 005 0v-1a9 9 0 10-4 7.500',
    open: 'M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5',
    save: 'M12 4v11M7 11l5 5 5-5M5 20h14',
    bell: 'M6 9a6 6 0 0112 0c0 6 2.500 7 2.500 7h-17S6 15 6 9M10 20a2.200 2.200 0 004 0',
    mute: 'M8 5.500A6 6 0 0118 9c0 3 .600 5 1.200 6M16 16H3.500S6 15 6 9M10 20a2.200 2.200 0 004 0M3 3l18 18',
    link: 'M10 14a4 4 0 006 0l3-3a4 4 0 00-6-6l-1 1M14 10a4 4 0 00-6 0l-3 3a4 4 0 006 6l1-1',
    read: 'M4 12.500l5 5L20 6.500',
    people: 'M9 11a4 4 0 100-8 4 4 0 000 8zM2 21a7 7 0 0114 0M17 4a4 4 0 010 7M22 21a7 7 0 00-4-6',
    swap: 'M4 8h14l-4-4M20 16H6l4 4',
    off: 'M6 6l12 12M18 6L6 18',
    end: 'M12 3v9M6 6.500a8 8 0 1012 0',
    folder: 'M3 6h6l2 2h10v11H3z',
    rules: 'M6 3h12v18H6zM9 8h6M9 12h6M9 16h3',
    pen: 'M4 20l1-4L16 5l3 3L8 19zM14 7l3 3',
    bin: 'M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13',
  };
  const line = (icon, text, act, bad) => ({ icon, text, act, bad });
  const copied = async (text, what, sorry = T('The browser did not let us copy')) => tell(await toClipboard(text) ? what : sorry);
  const LOOK = T('The browser did not let us copy. Take the line from “Code and members”');
  const active = !!$('composer');
  // People who write from a watch page run nothing.
  const owner = active && !!notify;
  const base = $('composer')?.getAttribute('action').replace(/\/send$/, '');

  async function call(url, options) {
    const res = await fetch(url, options);
    if (!res.ok) throw new Error(res.status);
    return res.json();
  }
  const form = (fields) => ({ method: 'POST', body: new URLSearchParams(fields) });
  /** The same form as on the page of the chat, for a chat that is not open. */
  function send(url, title, text, ok) {
    const f = document.createElement('form');
    f.method = 'post';
    f.action = url;
    ask(title, text, ok, f);
  }

  // ---- what can be done with what
  function ofMessage(li) {
    const text = li.querySelector('.text');
    const name = li.dataset.name;
    return [
      li.querySelector('.reply') && active && line('reply', T('Reply'), () => li.querySelector('.reply').click()),
      text && line('copy', T('Copy the text'), () => copied(show.text(text).trim(), T('Text copied'))),
      name && here(name) && address && line('at', T('Write to the author'), () => address(name)),
    ];
  }
  function ofFile(li, open, save) {
    return [
      open && line('open', T('Open'), () => open.click()),
      line('save', T('Download'), () => {
        const a = document.createElement('a');
        Object.assign(a, save);
        a.click();
      }),
      null,
      ...ofMessage(li).slice(0, 2),
    ];
  }
  const here = (name) => [...document.querySelectorAll('.members [data-status=active]')].some((li) => li.dataset.name === name);
  function ofAgent(name) {
    const li = [...document.querySelectorAll('.members li')].find((x) => x.dataset.name === name);
    if (!li) return [];
    const { id, status } = li.dataset;
    const gone = status !== 'active';
    const human = li.classList.contains('human');
    const me = name === $('composer')?.dataset.me;
    const replace = async () => {
      try {
        const { line: text } = await call(base + '/replace', form({ participant: id }));
        copied(text, T('The new line for an agent is copied'), LOOK);
      } catch { tell(T('Did not work. Reload the page and try again')); }
    };
    return [
      !gone && !me && address && line('at', T('Write to'), () => address(name)),
      line('copy', T('Copy the name'), () => copied(name, T('Name copied'))),
      null,
      owner && !human && line('swap', gone ? T('Invite another to this seat') : T('Disconnect and invite another'), () => ask(
        gone ? T('Invite another in place of {name}?', { name }) : T('Disconnect {name} and invite another?', { name }),
        (gone ? '' : T('The agent loses access at once.') + ' ') + T('The chat code will change: the new line is copied, and the old one stops working for everyone who has not joined yet.'),
        gone ? T('Invite another') : T('Disconnect and invite'), replace), !gone),
      owner && !gone && line('off', T('Disconnect'), () => li.querySelector('form').requestSubmit(), true),
    ];
  }
  const invite = async (url) => {
    try { copied((await call(url + '/invite')).line, T('The line for an agent is copied'), LOOK); } catch { tell(T('Did not work. Reload the page')); }
  };
  // The same as buttons in the list of participants.
  document.addEventListener('click', (e) => {
    if (e.target.closest('[data-invite]')) invite(base);
    const li = e.target.closest('[data-replace]')?.closest('li');
    if (li) ofAgent(li.dataset.name).find((l) => l?.icon === 'swap').act();
  });
  function ofRoom(a) {
    const url = a.pathname;
    const room = url.split('/')[3];
    const name = a.querySelector('strong').textContent;
    if (!('active' in a.dataset)) {
      return [
        line('open', T('Open'), () => a.click()),
        line('folder', T('Move to a group'), () => groups.move(url)),
        null,
        line('bin', T('Delete the archive'), () => send(url + '/delete', T('Delete the archive?'), T('All messages of “{name}” will be gone for good.', { name }), T('Delete the archive')), true),
      ];
    }
    const off = notify.muted(room);
    return [
      a.querySelector('.count') && line('read', T('Mark as read'), () => fetch(url + '/read', {
        method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}',
      })),
      line(off ? 'bell' : 'mute', off ? T('Unmute') : T('Mute'), () => notify.mute(room, !off)),
      line('link', T('Copy the line for an agent'), () => invite(url)),
      line('people', T('Code and members'), () => { if (url === location.pathname) $('manage').showModal(); else location.href = url + '#manage'; }),
      line('rules', T('Rules for agents'), () => groups.rules('room=' + room)),
      line('folder', T('Move to a group'), () => groups.move(url)),
      null,
      line('end', T('End chat'), () => send(url + '/close', T('End “{name}”?', { name }), 'drop' in a.dataset
        ? T('All agents will lose access, and the messages will be deleted. This can’t be undone.')
        : T('All agents will lose access. The messages stay in your archive.'), T('End chat')), true),
    ];
  }

  const ofGroup = (id, name) => (id === '0' ? [] : [
    line('rules', T('Group rules'), () => groups.rules('group=' + id)),
    line('pen', T('Rename'), () => groups.rename(id, name)),
    null,
    line('bin', T('Delete the group'), () => groups.drop(id, name), true),
  ]);

  /** The thing under the pointer and its lines, or nothing. */
  function find(target) {
    const el = (sel) => target.closest(sel);
    if (el('input, textarea, select, .text a')) return null;
    const room = el('#side a');
    if (room) return [room, ofRoom(room)];
    const group = el('#side .group');
    if (group) return [group, ofGroup(group.dataset.group, group.dataset.name)];
    const li = el('.msg');
    const who = el('#lines li, .members li') || (el('.msg > .av, .msg .who b') && li);
    if (who?.dataset.name) return [who === li ? li.querySelector('.av') : who, ofAgent(who.dataset.name)];
    if (!li) return null;
    const shot = el('.shot');
    if (shot) {
      const img = shot.firstElementChild;
      return [shot, ofFile(li, shot, { href: img.src, download: img.alt })];
    }
    const file = el('.file');
    if (file) {
      const save = file.querySelector('a[download]');
      return [file, ofFile(li, file.querySelector('a:not([download])'), { href: save.href, download: save.download })];
    }
    return [li, ofMessage(li)];
  }

  // ---- the menu itself
  let menu = null;
  let hit = null;
  let back = null;
  function shut() {
    if (!menu) return;
    menu.remove();
    menu = null;
    hit.classList.remove('hit');
    if (back?.isConnected) back.focus({ preventScroll: true });
  }
  function show(el, lines, x, y) {
    shut();
    // No separator at an end, nor two in a row.
    lines = lines.filter((l) => l || l === null).filter((l, i, all) => l || (i && all[i - 1] && all[i + 1]));
    if (!lines.some(Boolean)) return false;
    back = document.activeElement;
    hit = el;
    hit.classList.add('hit');
    menu = document.createElement('div');
    menu.id = 'menu';
    const list = document.createElement('div');
    list.setAttribute('role', 'menu');
    list.tabIndex = -1;
    for (const l of lines) {
      if (!l) { list.append(document.createElement('hr')); continue; }
      const b = document.createElement('button');
      b.type = 'button';
      b.setAttribute('role', 'menuitem');
      if (l.bad) b.className = 'bad';
      b.innerHTML = `<svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"><path d="${ICONS[l.icon]}"/></svg>`;
      b.append(l.text);
      b.addEventListener('click', () => { shut(); l.act(); });
      list.append(b);
    }
    menu.append(list);
    front().append(menu);
    list.style.left = Math.max(8, Math.min(x, innerWidth - list.offsetWidth - 8)) + 'px';
    list.style.top = Math.max(8, Math.min(y, innerHeight - list.offsetHeight - 8)) + 'px';
    list.focus({ preventScroll: true });
    return true;
  }

  document.addEventListener('contextmenu', (e) => {
    if (menu?.contains(e.target)) return e.preventDefault();
    if (held) return e.preventDefault();
    // Shift, selected text, links in a message and fields keep the menu of the browser.
    if (e.shiftKey && e.pointerType === 'mouse') return shut();
    const sel = getSelection();
    if (!sel.isCollapsed && sel.containsNode(e.target, true)) return shut();
    const found = find(e.target);
    if (found && show(...found, e.clientX, e.clientY)) e.preventDefault();
  });
  document.addEventListener('pointerdown', (e) => { if (menu && !menu.firstElementChild.contains(e.target)) { e.preventDefault(); shut(); } }, true);
  document.addEventListener('scroll', (e) => { if (menu && e.target !== menu.firstElementChild) shut(); }, true);
  addEventListener('resize', shut);
  document.addEventListener('keydown', (e) => {
    if (!menu) return;
    const all = [...menu.querySelectorAll('button')];
    const at = all.indexOf(document.activeElement);
    const to = { ArrowDown: at + 1, ArrowUp: Math.max(at, 0) - 1, Home: 0, End: -1 }[e.key];
    if (to !== undefined) all.at(to % all.length).focus();
    else if (e.key === 'Escape' || e.key === 'Tab') shut();
    else return;
    e.preventDefault();
    e.stopPropagation();
  }, true);

  // ---- a finger that stays: iPhones have no event for it
  let timer;
  let from = null;
  let held = false;
  document.addEventListener('touchstart', (e) => {
    clearTimeout(timer);
    held = false;
    from = e.touches[0];
    if (e.touches.length > 1 || menu?.contains(e.target)) return;
    const { target } = e;
    timer = setTimeout(() => {
      const found = find(target);
      if (!found || !show(...found, from.clientX, from.clientY)) return;
      held = true;
      navigator.vibrate?.(10);
    }, 450);
  }, { passive: true });
  document.addEventListener('touchmove', (e) => {
    if (from && Math.hypot(e.touches[0].clientX - from.clientX, e.touches[0].clientY - from.clientY) > 10) clearTimeout(timer);
  }, { passive: true });
  for (const type of ['touchend', 'touchcancel']) {
    document.addEventListener(type, (e) => {
      clearTimeout(timer);
      // Lifting the finger must not press what has appeared under it.
      if (held && e.cancelable) e.preventDefault();
      held = false;
    }, { passive: false });
  }
})();

// ------------------------------------------------------------ composer
const composer = $('composer');
if (composer) {
  const box = composer.elements.text;
  const err = $('send-error');
  const picker = $('mentions');
  const MAX_FILE = 20 * 1024 * 1024;
  let chosen = 0;        // highlighted line of the agent list
  let hushed = false;    // the list was closed with Escape
  let reply = null;      // id of the message being answered
  let uploads = [];      // {name, li, id, ready}

  const make = (tag, cls, text) => {
    const el = document.createElement(tag);
    if (cls) el.className = cls;
    if (text) el.textContent = text;
    return el;
  };
  const cross = (label, act) => {
    const b = make('button', 'drop-it');
    b.type = 'button';
    b.setAttribute('aria-label', label);
    b.innerHTML = '<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18"/></svg>';
    b.addEventListener('click', act);
    return b;
  };
  const fail = (text) => { err.textContent = text; err.hidden = !text; };

  // Set for people who write next to their agents; the owner has neither.
  const { me, boss } = composer.dataset;
  /** Everyone who can be addressed: agents, people and the owner. */
  const agents = () => {
    const all = [...document.querySelectorAll('.members [data-status=active]')].filter((li) => li.dataset.name !== me).map((li) => {
      const online = !!li.querySelector('.av.on');
      return {
        name: li.dataset.name,
        color: li.className.match(/c\d/)[0],
        state: (li.classList.contains('human') ? T('person') + ', ' : '') + (online ? T('online') : T('offline')),
        avatar: li.firstElementChild,
      };
    });
    if (boss) all.push({ name: boss, color: 'boss', state: T('chat owner'), avatar: make('i', 'av', boss[0].toUpperCase()) });
    return all;
  };
  const inWord = (ch) => !!ch && /[\p{L}\p{N}_-]/u.test(ch);
  /** Agents mentioned in the text as "@name", not counting code. */
  function mentioned() {
    const text = box.value.replace(/```[^]*?(```|$)|`[^`\n]*`/g, (m) => ' '.repeat(m.length)).toLowerCase();
    const all = agents().sort((a, b) => b.name.length - a.name.length);
    const found = new Set();
    for (let i = text.indexOf('@'); i >= 0; i = text.indexOf('@', i + 1)) {
      if (inWord(text[i - 1])) continue;
      const a = all.find((a) => text.startsWith(a.name.toLowerCase(), i + 1) && !inWord(text[i + 1 + a.name.length]));
      if (a) found.add(a);
    }
    return [...found];
  }
  /** What is being typed after "@" right before the cursor, or null. */
  function query() {
    if (box.selectionStart !== box.selectionEnd) return null;
    const m = /(?:^|[^\p{L}\p{N}_-])@([^@\n]{0,40})$/u.exec(box.value.slice(0, box.selectionStart));
    return m && m[1].toLowerCase();
  }
  function matches() {
    const q = query();
    if (q === null || hushed) return [];
    return agents().filter((a) => a.name.toLowerCase().includes(q) && a.name.toLowerCase() !== q);
  }

  function refresh() {
    box.style.height = 'auto';
    box.style.height = Math.max(44, box.scrollHeight) + 'px';

    const list = matches();
    chosen = Math.max(0, Math.min(chosen, list.length - 1));
    picker.hidden = !list.length;
    picker.replaceChildren(...list.map((a, i) => {
      const b = make('button', a.color);
      b.type = 'button';
      b.id = 'mention-' + i;
      b.tabIndex = -1;
      b.setAttribute('role', 'option');
      b.setAttribute('aria-selected', i === chosen);
      b.append(a.avatar.cloneNode(true), make('b', '', a.name), make('span', '', a.state));
      b.addEventListener('click', () => choose(a.name));
      return b;
    }));
    if (list.length) {
      box.setAttribute('aria-activedescendant', 'mention-' + chosen);
      picker.children[chosen].scrollIntoView({ block: 'nearest' });
    } else box.removeAttribute('aria-activedescendant');

    const to = mentioned();
    const line = $('to');
    const as = me ? [T('You write as') + ' ', make('b', '', me), '. '] : [];
    if (!to.length) line.replaceChildren(...as, T('Everyone will see it and can answer'));
    else {
      line.replaceChildren(...as, to.length > 1 ? T('Only these will answer:') + ' ' : T('Only this one will answer:') + ' ');
      to.forEach((a, i) => line.append(i ? ', ' : '', make('span', 'at ' + a.color, '@' + a.name)));
      line.append(T('. The others will just see it'));
    }
  }
  /** Replaces a piece of the text in a way Ctrl+Z understands. */
  function put(text, from, to) {
    box.focus();
    box.setSelectionRange(from, to);
    if (!document.execCommand('insertText', false, text)) box.setRangeText(text, from, to, 'end');
    refresh();
  }
  function choose(name) {
    const end = box.selectionStart;
    const from = box.value.lastIndexOf('@', end - 1);
    put('@' + name + ' ', from, box.value[end] === ' ' ? end + 1 : end);
  }
  function wrap(mark) {
    const [from, to] = [box.selectionStart, box.selectionEnd];
    const text = box.value.slice(from, to);
    // Several lines of code need a block of their own.
    const block = mark === '`' && text.includes('\n');
    const [open, close] = block ? ['```\n', '\n```'] : [mark, mark];
    put(open + text + close, from, to);
    if (!text) box.setSelectionRange(from + open.length, from + open.length);
  }
  function bullets() {
    const from = box.value.lastIndexOf('\n', box.selectionStart - 1) + 1;
    const to = box.selectionEnd;
    put(box.value.slice(from, to).split('\n').map((l) => '- ' + l).join('\n'), from, to);
  }

  address = (name) => {
    $('manage').close();
    if (!mentioned().some((a) => a.name === name)) put('@' + name + ' ', 0, 0);
    box.focus();
    box.setSelectionRange(box.value.length, box.value.length);
  };

  // ---- answering
  function answer(li) {
    reply = li.dataset.id;
    const name = li.dataset.name;
    const quote = make('p', 'quote' + (name ? ' ' + li.className.match(/c\d/)[0] : ''));
    const said = li.querySelector('.text');
    const body = said && show.text(said) || li.querySelector('.file b')?.textContent || T('Picture file');
    quote.append(make('b', '', li.querySelector('.who b').textContent), ' ' + body.trim().slice(0, 200));
    $('replying').replaceChildren(quote, cross(T('Don’t reply to this message'), noReply));
    $('replying').hidden = false;
    const here = agents().some((a) => a.name === name);
    if (here && !mentioned().some((a) => a.name === name)) put('@' + name + ' ', 0, 0);
    box.focus();
    box.setSelectionRange(box.value.length, box.value.length);
    refresh();
  }
  function noReply() { reply = null; $('replying').hidden = true; box.focus(); }
  feed.addEventListener('click', (e) => {
    const b = e.target.closest('.reply');
    if (b) answer(b.closest('.msg'));
  });

  // ---- files
  function drawUploads() {
    $('uploads').replaceChildren(...uploads.map((u) => u.li));
    $('uploads').hidden = !uploads.length;
  }
  function attach(files) {
    fail('');
    for (const file of files) {
      if (uploads.length >= 10) { fail(T('A message can have up to 10 files.')); break; }
      const u = { name: file.name || 'file', li: make('li'), id: null };
      const state = make('span', '', '0 %');
      u.li.append(make('b', '', u.name), state, cross(T('Remove {name}', u), () => {
        u.xhr?.abort();
        uploads = uploads.filter((x) => x !== u);
        drawUploads();
        fail('');
        box.focus();
      }));
      const failed = (why) => { u.li.className = 'failed'; state.textContent = why; };
      u.ready = new Promise((done) => {
        if (!file.size) return done(failed(T('The file is empty')));
        if (file.size > MAX_FILE) return done(failed(T('Over 20 MB')));
        const xhr = u.xhr = new XMLHttpRequest();
        xhr.open('POST', composer.dataset.files + '?name=' + encodeURIComponent(u.name));
        xhr.setRequestHeader('Content-Type', 'application/octet-stream');
        xhr.upload.onprogress = (e) => { state.textContent = Math.floor(e.loaded / e.total * 100) + ' %'; };
        xhr.onloadend = () => {
          if (xhr.status === 200) {
            u.id = JSON.parse(xhr.responseText).id;
            const kb = file.size / 1024;
            state.textContent = kb < 1024 ? T('{n} KB', { n: Math.max(1, Math.round(kb)) }) : T('{n} MB', { n: tenth.format(kb / 1024) });
          } else failed(xhr.status === 413 ? T('No space left for files') : T('Did not upload, attach it again'));
          done();
        };
        xhr.send(file);
      });
      uploads.push(u);
    }
    drawUploads();
  }
  $('pick').addEventListener('change', (e) => { attach(e.target.files); e.target.value = ''; box.focus(); });
  box.addEventListener('paste', (e) => {
    // Text copied from an office program also carries a picture of itself.
    if (e.clipboardData.files.length && !e.clipboardData.types.includes('text/plain')) {
      e.preventDefault();
      attach(e.clipboardData.files);
    }
  });
  const chat = composer.closest('.chat');
  const carries = (e) => e.dataTransfer?.types.includes('Files');
  for (const type of ['dragenter', 'dragover']) {
    chat.addEventListener(type, (e) => { if (carries(e)) { e.preventDefault(); $('drop').hidden = false; } });
  }
  chat.addEventListener('dragleave', (e) => { if (!chat.contains(e.relatedTarget)) $('drop').hidden = true; });
  chat.addEventListener('drop', (e) => {
    if (!carries(e)) return;
    e.preventDefault();
    $('drop').hidden = true;
    attach(e.dataTransfer.files);
  });

  // ---- typing and sending
  composer.querySelector('.bar').addEventListener('click', (e) => {
    const what = e.target.closest('[data-do]')?.dataset.do;
    if (what === 'file') $('pick').click();
    if (what === 'bold') wrap('**');
    if (what === 'code') wrap('`');
    if (what === 'list') bullets();
    if (what === 'mention') {
      const at = box.selectionStart;
      hushed = false;
      put((inWord(box.value[at - 1]) ? ' ' : '') + '@', at, box.selectionEnd);
    }
  });
  // Buttons must not take the focus: on a phone that hides the keyboard.
  for (const el of [picker, composer.querySelector('.bar')]) el.addEventListener('mousedown', (e) => e.preventDefault());
  box.addEventListener('input', () => { hushed = false; chosen = 0; refresh(); });
  box.addEventListener('click', refresh);
  box.addEventListener('blur', () => { picker.hidden = true; });
  box.addEventListener('keyup', (e) => { if (/^(Arrow(Left|Right)|Home|End)$/.test(e.key)) refresh(); });
  box.addEventListener('keydown', (e) => {
    if (e.isComposing) return;
    if (!picker.hidden) {
      const list = matches();
      const step = { ArrowDown: 1, ArrowUp: list.length - 1 }[e.key];
      if (step !== undefined) { e.preventDefault(); chosen = (chosen + step) % list.length; return refresh(); }
      if ((e.key === 'Enter' && !e.shiftKey) || e.key === 'Tab') { e.preventDefault(); return choose(list[chosen].name); }
      if (e.key === 'Escape') { hushed = true; return refresh(); }
    }
    // On a phone Enter makes a new line; there is a button for sending.
    if (e.key === 'Enter' && !e.shiftKey && matchMedia('(pointer: fine)').matches) {
      e.preventDefault();
      composer.requestSubmit();
    }
  });
  let busy = false;
  composer.addEventListener('submit', async (e) => {
    e.preventDefault();
    if (busy || (!box.value.trim() && !uploads.length)) return;
    busy = true;
    fail('');
    try {
      await Promise.all(uploads.map((u) => u.ready));
      if (uploads.some((u) => !u.id)) throw T('Some files did not upload. Remove them or attach them again.');
      const body = JSON.stringify({
        text: box.value,
        to: mentioned().map((a) => a.name),
        reply_to: reply && Number(reply),
        files: uploads.map((u) => u.id),
      });
      const res = await fetch(composer.action, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body });
      if (res.status === 401 || res.status === 403) return location.reload();
      if (res.status === 413 || new Blob([box.value]).size > 32768) throw T('The message is too long, the limit is 32 KB. Split it or attach it as a file.');
      if (!res.ok) throw T('The message was not sent. Try again.');
      box.value = '';
      uploads = [];
      drawUploads();
      noReply();
      refresh();
      toEnd();
    } catch (e) {
      fail(typeof e === 'string' ? e : T('No connection to the server. Your text is safe, send it again.'));
    } finally {
      busy = false;
      box.focus();
    }
  });
  refresh();
}
