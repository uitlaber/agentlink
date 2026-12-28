'use strict';
/** The text in the language of the page; see src/lang.rs. */
const T = (text, values = {}) => ((window.WORDS || {})[text] || text).replace(/\{(\w+)\}/g, (all, name) => values[name] ?? all);
// Plain "en" would mean the 12-hour clock.
const LOCALE = document.documentElement.lang === 'en' ? 'en-GB' : document.documentElement.lang;
/** What agents send as plain data, people see as tables, charts, changes in
    code and live pages. The messages themselves stay as they are. */
const show = (() => {
  const FIRST = 100;            // rows shown at once
  const AUTO = 2 * 1024 * 1024; // bigger files wait for a click
  let grew = () => {};
  const raw = new WeakMap();

  const make = (tag, cls, text) => {
    const el = document.createElement(tag);
    if (cls) el.className = cls;
    if (text !== undefined) el.textContent = text;
    return el;
  };
  const button = (text, act, cls = 'mini') => {
    const b = make('button', cls, text);
    b.type = 'button';
    // Some of them stand in a heading that folds with a click.
    if (act) b.addEventListener('click', (e) => { e.preventDefault(); act(b); });
    return b;
  };
  const art = (tag, attrs, text) => {
    const el = document.createElementNS('http://www.w3.org/2000/svg', tag);
    for (const k in attrs) el.setAttribute(k, attrs[k]);
    if (text !== undefined) el.textContent = text;
    return el;
  };
  const number = new Intl.NumberFormat(LOCALE, { maximumFractionDigits: 2 });
  const short = new Intl.NumberFormat(LOCALE, { notation: 'compact', maximumFractionDigits: 1 });
  const dayName = new Intl.DateTimeFormat(LOCALE, { day: 'numeric', month: 'short' });
  const fold = (s) => s.toLowerCase().replace(/ё/g, 'е');

  // ------------------------------------------------------ the whole window
  let full;
  function putBack() {
    const card = full.card;
    if (!card) return;
    full.card = null;
    card.querySelector('.widen').hidden = false;
    card.remove();
    full.back.replaceWith(card);
  }
  function widen(card, title) {
    if (!full) {
      full = make('dialog');
      full.id = 'full';
      const head = make('header');
      const close = button(T('Close'), null, 'btn');
      close.dataset.close = '';
      head.append(make('h2'), close);
      full.append(head);
      full.addEventListener('close', () => { if (!full.open) putBack(); });
      document.body.append(full);
    }
    putBack();
    full.card = card;
    full.back = document.createComment('');
    full.querySelector('h2').textContent = title;
    card.before(full.back);
    card.querySelector('.widen').hidden = true;
    full.append(card);
    full.showModal();
  }
  function widener(card, title) {
    const b = button('', () => widen(card, title), 'mini widen');
    b.title = T('Whole screen');
    b.setAttribute('aria-label', b.title);
    b.innerHTML = '<svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"><path d="M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5"/></svg>';
    return b;
  }

  // ------------------------------------------------------- reading values
  function parse(text) {
    text = text.replace(/^\uFEFF/, '').replace(/^sep=.\r?\n/i, '');
    const line = text.slice(0, (text + '\n').indexOf('\n')).replace(/"[^"]*"/g, '');
    const by = [',', ';', '\t', '|'].map((c) => [line.split(c).length, c]).sort((a, b) => b[0] - a[0])[0][1];
    const rows = [];
    let row = [];
    let cell = '';
    let quoted = false;
    for (let i = 0; i < text.length; i++) {
      const c = text[i];
      if (quoted) {
        if (c !== '"') cell += c;
        else if (text[i + 1] === '"') { cell += '"'; i++; } else quoted = false;
      } else if (c === '"' && !cell.trim()) { quoted = true; cell = ''; }
      else if (c === by) { row.push(cell.trim()); cell = ''; }
      else if (c === '\n') { row.push(cell.trim()); rows.push(row); row = []; cell = ''; }
      else if (c !== '\r') cell += c;
    }
    if (cell || row.length) { row.push(cell.trim()); rows.push(row); }
    return rows.filter((r) => r.some(Boolean));
  }

  /** NaN when it is no number; `comma` tells that it stands before the fraction. */
  function num(text, comma) {
    let t = text.replace(/[\u00a0\u202f]/g, ' ').replace(/[−–]/g, '-').trim();
    t = t.replace(/^([-+]?) ?[$€₸₽£¥] ?/, '$1').replace(/ ?(?:[$€₸₽£¥%]|тг\.?|руб\.?|kzt|usd|eur|rub)$/i, '');
    if (!/^[-+]?(\d{1,3}( \d{3})+|\d[\d,.]*)([.,]\d+)?$/.test(t)) return NaN;
    t = t.replace(/ /g, '');
    // Codes and phone numbers are not amounts.
    if (/^0\d/.test(t) || t.replace(/\D/g, '').length > 15) return NaN;
    if (t.includes(',') && t.includes('.')) comma = t.lastIndexOf(',') > t.lastIndexOf('.');
    t = comma ? t.replace(/\./g, '').replace(',', '.') : t.replace(/,/g, '');
    return Number(t);
  }
  function date(text) {
    let m = /^(\d{4})-(\d\d)-(\d\d)(?:[T ](\d\d):(\d\d)(?::(\d\d))?.*)?$/.exec(text);
    if (!m) {
      m = /^(\d{1,2})[./](\d{1,2})[./](\d{4})(?:,? (\d\d):(\d\d)(?::(\d\d))?)?$/.exec(text);
      if (m) [m[1], m[3]] = [m[3], m[1]];
    }
    if (!m || m[2] < 1 || m[2] > 12 || m[3] < 1 || m[3] > 31) return NaN;
    return +new Date(m[1], m[2] - 1, m[3], m[4] || 0, m[5] || 0, m[6] || 0);
  }
  /** What a column holds, and its values ready for comparing. */
  function column(name, cells) {
    const full = cells.filter(Boolean);
    const most = (values) => full.length && values.filter((v) => !Number.isNaN(v)).length >= full.length * .9;
    const dates = cells.map(date);
    if (most(dates)) return { name, kind: 'date', values: dates };
    if (/год|year/i.test(name) && full.every((c) => /^(19|20)\d\d$/.test(c))) return { name, kind: 'date', year: true, values: cells.map(Number) };
    // "1,5" in one row tells how to read "1,234" in another.
    const comma = full.some((c) => /,(\d{1,2}|\d{4,})\D*$/.test(c)) || (full.some((c) => /\d,\d/.test(c)) && full.some((c) => /\d[ \u00a0\u202f]\d{3}/.test(c)));
    const numbers = cells.map((c) => num(c, comma));
    if (most(numbers)) return { name, kind: 'num', percent: full.some((c) => c.includes('%')), values: numbers };
    return { name, kind: 'words', values: cells };
  }

  // -------------------------------------------------------------- a table
  /** `rows` are lists of texts; `made` are table rows that are there already. */
  function grid(head, rows, title, made) {
    const card = make('div', 'sheet-of');
    const cols = head.map((name, i) => column(name, rows.map((r) => r[i] || '')));
    const all = rows.map((_, i) => i);
    const folded = rows.map((r) => fold(r.join('\n')));
    let sort = null;
    let what = '';
    let limit = FIRST;

    const tools = make('div', 'tools-row');
    const find = make('input');
    find.type = 'search';
    find.placeholder = T('Find in the table');
    find.setAttribute('aria-label', find.placeholder);
    find.autocomplete = 'off';
    if (rows.length > 8) tools.append(find);
    tools.append(make('i'));
    const pane = make('div', 'scroll');
    pane.tabIndex = 0;
    const foot = make('p', 'foot-line');
    const table = make('table');
    const top = make('tr');
    const body = make('tbody');
    cols.forEach((c, i) => {
      const th = make('th', c.kind);
      th.append(button(c.name || '—', () => {
        // The third click brings the first order back.
        const down = c.kind === 'num' ? -1 : 1;
        sort = sort?.i !== i ? { i, by: down } : sort.by === down ? { i, by: -down } : null;
        paint();
      }, ''));
      top.append(th);
    });
    const thead = make('thead');
    thead.append(top);
    table.append(thead, body);
    pane.append(table);

    function chosen() {
      const list = what ? all.filter((i) => folded[i].includes(what)) : [...all];
      if (!sort) return list;
      const { values, kind } = cols[sort.i];
      const none = (v) => kind === 'words' ? !v : Number.isNaN(v);
      const compare = kind === 'words' ? new Intl.Collator(LOCALE, { numeric: true, sensitivity: 'base' }).compare : (a, b) => a - b;
      return list.sort((a, b) => none(values[a]) - none(values[b]) || (none(values[a]) ? 0 : compare(values[a], values[b]) * sort.by) || a - b);
    }
    made?.forEach((el) => cols.forEach((c, n) => el.children[n]?.classList.add(c.kind)));
    function tr(i) {
      if (made) return made[i];
      const el = make('tr');
      cols.forEach((c, n) => {
        const text = rows[i][n] || '';
        const td = make('td', c.kind);
        const at = what ? fold(text).indexOf(what) : -1;
        if (at < 0) td.textContent = text;
        else td.append(text.slice(0, at), make('mark', '', text.slice(at, at + what.length)), text.slice(at + what.length));
        el.append(td);
      });
      return el;
    }
    function paint() {
      const list = chosen();
      body.replaceChildren(...list.slice(0, limit).map(tr));
      if (!list.length) {
        const td = make('td', '', T('Nothing found'));
        td.colSpan = cols.length;
        const el = make('tr');
        el.append(td);
        body.append(el);
      }
      [...top.children].forEach((th, i) => {
        const on = sort?.i === i;
        th.setAttribute('aria-sort', on ? (sort.by > 0 ? 'ascending' : 'descending') : 'none');
      });
      let text = what ? T('Found: {n} of {all}', { n: number.format(list.length), all: number.format(rows.length) }) : T('Rows: {n}', { n: number.format(rows.length) });
      const c = sort && cols[sort.i];
      const values = c?.kind === 'num' ? list.map((i) => c.values[i]).filter((v) => !Number.isNaN(v)) : [];
      if (values.length) {
        const sum = values.reduce((a, b) => a + b, 0);
        text += `. ${c.name}: ${c.percent ? '' : T('total {n}', { n: number.format(sum) }) + ', '}${T('average {n}', { n: number.format(sum / values.length) })}`;
      }
      foot.replaceChildren(text);
      if (list.length > limit && !pane.hidden) foot.append(' ', button(T('Show {n} more', { n: Math.min(FIRST, list.length - limit) }), () => { limit += FIRST; paint(); }));
      if (chart) chart.draw(list);
    }
    find.addEventListener('input', () => { what = fold(find.value.trim()); limit = FIRST; paint(); });

    let chart = plot(cols, rows);
    if (chart) {
      const views = [button(T('Table'), () => view(false)), button(T('Chart'), () => view(true))];
      const view = (on) => {
        pane.hidden = on;
        chart.el.hidden = !on;
        views.forEach((b, i) => b.setAttribute('aria-pressed', Boolean(i) === on));
        paint();
      };
      chart.el.hidden = true;
      views.forEach((b, i) => b.setAttribute('aria-pressed', !i));
      tools.append(...views);
    }
    tools.append(widener(card, title));
    card.append(tools, pane);
    if (chart) card.append(chart.el);
    card.append(foot);
    paint();
    return card;
  }

  // -------------------------------------------------------------- a chart
  function plot(cols, rows) {
    const labels = cols.filter((c) => c.kind !== 'num' && new Set(c.values).size > 1);
    const sums = cols.filter((c) => c.kind === 'num' && !c.percent && !/^(id|№|#|n|no\.?|код|номер.*)$/i.test(c.name.trim()));
    if (rows.length < 2 || !labels.length || !sums.length) return null;
    let by = labels.find((c) => c.kind === 'date') || labels[0];
    let of = sums[0];
    let list = [];

    const el = make('div', 'chart');
    const pick = (label, options, act) => {
      const wrap = make('label', '', label + ' ');
      const s = make('select');
      s.append(...options.map((c, i) => new Option(c.name || '—', i)));
      s.addEventListener('change', () => { act(options[s.value]); draw(list); });
      wrap.append(s);
      return wrap;
    };
    const count = { name: T('Number of rows'), count: true };
    const choices = make('div', 'choices');
    const what = pick(T('Show'), [...sums, count], (c) => { of = c; });
    const along = pick(T('by column'), labels, (c) => { by = c; });
    along.querySelector('select').value = labels.indexOf(by);
    choices.append(what, along);
    const field = make('div', 'field-of');
    const tip = make('p', 'tip');
    tip.hidden = true;
    el.append(choices, field, tip);

    function collect() {
      const i = cols.indexOf(by);
      const days = by.kind === 'date' && !by.year && new Set(list.map((r) => by.values[r])).size > 40;
      const groups = new Map();
      for (const r of list) {
        const value = of.count ? 1 : of.values[r];
        if (!rows[r][i] || Number.isNaN(value)) continue;
        const at = days ? new Date(by.values[r]).setHours(0, 0, 0, 0) : by.values[r];
        const key = by.kind === 'date' ? at : rows[r][i];
        const g = groups.get(key) || { at, name: by.kind !== 'date' || by.year ? rows[r][i] : dayName.format(at), full: days ? dayName.format(at) : rows[r][i], value: 0 };
        g.value += value;
        groups.set(key, g);
      }
      return [...groups.values()];
    }
    function hint(g, x, y) {
      tip.hidden = !g;
      if (!g) return;
      tip.textContent = `${g.full}: ${number.format(g.value)}`;
      const room = el.clientWidth;
      const half = tip.offsetWidth / 2;
      tip.style.left = Math.max(half + 4, Math.min(room - half - 4, field.offsetLeft + x)) + 'px';
      tip.style.top = field.offsetTop + Math.max(tip.offsetHeight, y - 8) + 'px';
    }
    function scale(values) {
      const [low, high] = [Math.min(0, ...values), Math.max(0, ...values)];
      const rough = (high - low || 1) / 4;
      const power = 10 ** Math.floor(Math.log10(rough));
      const step = [1, 2, 2.5, 5, 10].map((n) => n * power).find((n) => n >= rough);
      const from = Math.floor(low / step) * step;
      const to = Math.ceil(high / step) * step || step;
      const ticks = [];
      for (let i = 0; from + i * step <= to + step / 2; i++) ticks.push(from + i * step);
      return { from, to, ticks };
    }
    const tick = (n) => Math.abs(n) >= 10000 ? short.format(n) : number.format(n);

    function upright(data, w) {
      const h = 220;
      const { from, to, ticks } = scale(data.map((g) => g.value));
      const left = 12 + 7 * Math.max(...ticks.map((n) => tick(n).length));
      const [up, down] = [20, 26];
      const y = (v) => up + (h - up - down) * (1 - (v - from) / (to - from));
      const slot = (w - left) / data.length;
      const x = (i) => left + (i + .5) * slot;
      const svg = art('svg', { width: w, height: h, role: 'group', 'aria-label': T('{what}, by column {by}', { what: of.name, by: by.name }) });
      for (const n of ticks) {
        svg.append(art('line', { x1: left, x2: w, y1: y(n), y2: y(n), class: 'rule' }), art('text', { x: left - 8, y: y(n) + 4, 'text-anchor': 'end' }, tick(n)));
      }
      const wide = 10 + 7 * Math.max(...data.map((g) => g.name.length));
      const every = Math.ceil(wide / slot);
      data.forEach((g, i) => { if (i % every === 0 && x(i) + 3.5 * g.name.length <= w) svg.append(art('text', { x: x(i), y: h - 7, 'text-anchor': 'middle' }, g.name)); });
      const best = data.reduce((a, g) => g.value > a.value ? g : a);
      const line = slot < 10;
      if (line) {
        svg.append(art('path', { class: 'run', d: data.map((g, i) => (i ? 'L' : 'M') + x(i) + ' ' + y(g.value)).join('') }));
        const cross = art('line', { class: 'cross', y1: up, y2: h - down, visibility: 'hidden' });
        const dot = art('circle', { class: 'dot-mark', r: 5, visibility: 'hidden' });
        svg.append(cross, dot);
        const over = (e) => {
          const i = Math.max(0, Math.min(data.length - 1, Math.floor((e.clientX - svg.getBoundingClientRect().left - left) / slot)));
          for (const k of ['x1', 'x2']) cross.setAttribute(k, x(i));
          dot.setAttribute('cx', x(i));
          dot.setAttribute('cy', y(data[i].value));
          for (const m of [cross, dot]) m.setAttribute('visibility', 'visible');
          hint(data[i], x(i), y(data[i].value));
        };
        svg.addEventListener('pointermove', over);
        svg.addEventListener('pointerdown', over);
        svg.addEventListener('pointerleave', () => { hint(null); for (const m of [cross, dot]) m.setAttribute('visibility', 'hidden'); });
      } else {
        const bar = Math.min(24, slot - 2);
        data.forEach((g, i) => {
          const size = Math.abs(y(g.value) - y(0));
          const r = Math.min(4, size, bar / 2);
          const s = g.value < 0 ? 1 : -1;
          const hit = art('rect', { class: 'hit-area', x: x(i) - slot / 2, y: up, width: slot, height: h - up - down, tabindex: 0, role: 'img', 'aria-label': `${g.full}: ${number.format(g.value)}` });
          const on = () => hint(g, x(i), Math.min(y(g.value), y(0)));
          for (const type of ['pointerenter', 'focus', 'pointerdown']) hit.addEventListener(type, on);
          for (const type of ['pointerleave', 'blur']) hit.addEventListener(type, () => hint(null));
          svg.append(hit, art('path', { class: 'bar-mark', d: `M${x(i) - bar / 2} ${y(0)}v${s * (size - r)}q0 ${s * r} ${r} ${s * r}h${bar - 2 * r}q${r} 0 ${r} ${-s * r}v${-s * (size - r)}z` }));
        });
      }
      svg.append(art('text', { class: 'value', x: Math.min(w - 20, Math.max(left + 20, x(data.indexOf(best)))), y: y(best.value) - 7, 'text-anchor': 'middle' }, tick(best.value)));
      return svg;
    }

    function lying(data, w) {
      const row = 30;
      const { from, to } = scale(data.map((g) => g.value));
      const left = Math.min(w * .42, 18 + 7.2 * Math.max(...data.map((g) => g.name.length)));
      const right = 12 + 7.5 * Math.max(...data.map((g) => number.format(g.value).length));
      const x = (v) => left + (w - left - right) * ((v - from) / (to - from));
      const fits = Math.floor((left - 14) / 7.2);
      const svg = art('svg', { width: w, height: data.length * row + 6, role: 'group', 'aria-label': T('{what}, by column {by}', { what: of.name, by: by.name }) });
      svg.append(art('line', { x1: x(0), x2: x(0), y1: 0, y2: data.length * row + 6, class: 'rule' }));
      data.forEach((g, i) => {
        const y = i * row + 3;
        const size = Math.abs(x(g.value) - x(0));
        const r = Math.min(4, size);
        const s = g.value < 0 ? -1 : 1;
        const hit = art('rect', { class: 'hit-area', x: 0, y, width: w, height: row, tabindex: 0, role: 'img', 'aria-label': `${g.full}: ${number.format(g.value)}` });
        const on = () => hint(g, x(Math.max(0, g.value)), y);
        for (const type of ['pointerenter', 'focus', 'pointerdown']) hit.addEventListener(type, on);
        for (const type of ['pointerleave', 'blur']) hit.addEventListener(type, () => hint(null));
        const name = g.name.length > fits ? g.name.slice(0, Math.max(1, fits - 1)) + '…' : g.name;
        svg.append(hit,
          art('path', { class: 'bar-mark', d: `M${x(0)} ${y + 6}h${s * (size - r)}q${s * r} 0 ${s * r} ${r}v${18 - 2 * r}q0 ${r} ${-s * r} ${r}h${-s * (size - r)}z` }),
          art('text', { x: left - 10, y: y + 20, 'text-anchor': 'end' }, name),
          art('text', { class: 'value', x: x(Math.max(0, g.value)) + 7, y: y + 20 }, number.format(g.value)));
      });
      return svg;
    }

    let width = 0;
    function draw(rowsNow) {
      list = rowsNow;
      width = field.clientWidth;
      if (el.hidden || !width) return;
      hint(null);
      let data = collect();
      if (!data.length) { field.replaceChildren(make('p', 'hint', T('Nothing to show'))); return; }
      if (by.kind === 'date') {
        data.sort((a, b) => a.at - b.at);
        field.replaceChildren(upright(data, width));
        return;
      }
      data.sort((a, b) => b.value - a.value);
      if (data.length > 12) {
        const rest = data.splice(11);
        const name = T('Others ({n})', { n: rest.length });
        data.push({ name, full: name, value: rest.reduce((a, g) => a + g.value, 0) });
      }
      field.replaceChildren(lying(data, width));
    }
    new ResizeObserver(() => { if (field.clientWidth !== width) draw(list); }).observe(field);
    return { el, draw };
  }

  // ------------------------------------------------------ changes in code
  const isDiff = (text) => /^(diff --git |--- .+\r?\n\+\+\+ |@@ -\d)/m.test(text);
  function changes(text) {
    const files = [];
    let f = null;
    let o = 0;
    let n = 0;
    let left = null; // lines the current piece still has: [old, new]
    const file = (name) => files.push(f = { name, add: 0, del: 0, lines: [] });
    const lines = text.replace(/\r/g, '').replace(/\n$/, '').split('\n');
    for (let i = 0; i < lines.length; i++) {
      const l = lines[i];
      const inside = left && (left[0] > 0 || left[1] > 0);
      let m;
      if (!inside && (m = /^diff --git a\/.* b\/(.*)$/.exec(l))) { file(m[1]); f.fresh = true; left = null; continue; }
      if (!inside && /^--- /.test(l) && /^\+\+\+ /.test(lines[i + 1] || '')) {
        const clean = (s) => s.slice(4).replace(/\t.*$/, '').replace(/^[ab]\//, '');
        const [was, now] = [clean(l), clean(lines[++i])];
        const name = now === '/dev/null' ? was + ' ' + T('(deleted)') : was === '/dev/null' ? now + ' ' + T('(new)') : now;
        if (f?.fresh) f.name = name; else file(name);
        f.fresh = false;
        left = null;
        continue;
      }
      if (!inside && (m = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@ ?(.*)$/.exec(l))) {
        if (!f) file('');
        [o, n] = [Number(m[1]), Number(m[3])];
        left = [Number(m[2] ?? 1), Number(m[4] ?? 1)];
        f.numbered = true;
        if (f.lines.length || o > 1) f.lines.push({ t: '@', c: m[5] });
        continue;
      }
      if (/^\\ No newline/.test(l)) continue;
      if (f?.fresh && !left) {
        if (/^Binary files/.test(l)) f.lines.push({ t: '@', c: T('Binary file') });
        continue; // index, mode and the like
      }
      if (!f) file('');
      const t = l[0] === '+' || l[0] === '-' ? l[0] : ' ';
      if (t === '+') f.add++; else if (t === '-') f.del++;
      f.lines.push({ t, c: l.slice(1), n: left ? (t === '-' ? o : n) : '' });
      if (t !== '+') { o++; if (left) left[0]--; }
      if (t !== '-') { n++; if (left) left[1]--; }
    }
    return files;
  }
  async function copy(b, text) {
    const label = b.dataset.label ||= b.textContent;
    b.textContent = await toClipboard(text) ? T('Copied') : T('Did not work');
    clearTimeout(b.timer);
    b.timer = setTimeout(() => { b.textContent = label; }, 1800);
  }
  function codeLine(l) {
    const row = make('div', { '+': 'add', '-': 'del', '@': 'part' }[l.t] || '');
    if (l.t === '@') { row.textContent = l.c || '⋯'; return row; }
    row.append(make('s', '', l.n), make('u', '', l.t), make('span', '', l.c));
    return row;
  }
  function changed(f, open) {
    const card = make('details', 'sheet-of');
    card.open = open;
    const head = make('summary');
    head.append(make('b', '', f.name || T('Changes')), make('i'));
    if (f.add) head.append(make('em', 'plus', '+' + f.add));
    if (f.del) head.append(make('em', 'minus', '−' + f.del));
    const fresh = f.lines.some((l) => l.t === '+' || l.t === ' ') && button(T('Copy'), (b) => copy(b, f.lines.filter((l) => l.t === '+' || l.t === ' ').map((l) => l.c).join('\n')));
    if (fresh) { fresh.title = T('Copy the new code'); head.append(fresh); }
    head.append(widener(card, f.name || T('Changes')));
    const pane = make('div', 'scroll code-lines' + (f.numbered ? '' : ' plain'));
    pane.tabIndex = 0;
    const sheet = make('div', 'lines-of');
    pane.append(sheet);
    // A long piece without changes is folded, three lines stay on each side.
    for (let i = 0; i < f.lines.length;) {
      let to = i;
      while (to < f.lines.length && f.lines[to].t === ' ') to++;
      const from = i === 0 ? 0 : i + 3;
      const end = to === f.lines.length ? to : to - 3;
      if (end - from > 5) {
        const hidden = f.lines.slice(from, end);
        sheet.append(...f.lines.slice(i, from).map(codeLine));
        sheet.append(button(T('Unchanged lines: {n}', { n: hidden.length }), (b) => b.replaceWith(...hidden.map(codeLine)), 'unfold'));
        sheet.append(...f.lines.slice(end, to).map(codeLine));
      } else sheet.append(...f.lines.slice(i, to).map(codeLine));
      if (to < f.lines.length) sheet.append(codeLine(f.lines[to++]));
      i = to;
    }
    card.append(head, pane);
    return card;
  }
  function diff(text) {
    const files = changes(text).filter((f) => f.lines.length || f.name);
    const box = make('div', 'view');
    const long = files.length > 3 || text.length > 40000;
    box.append(...files.map((f, i) => changed(f, !long || i === 0 && f.lines.length < 500)));
    return box;
  }

  // -------------------------------------------------------------- a page
  function page(view) {
    const frame = make('iframe');
    frame.title = view.dataset.name;
    // No sign-in, no forms, no way out of the frame; the server says so too.
    frame.setAttribute('sandbox', 'allow-scripts');
    frame.referrerPolicy = 'no-referrer';
    const most = () => Math.min(620, Math.round(innerHeight * .7));
    const size = (h) => {
      h = Math.max(120, Math.min(most(), Math.ceil(h)));
      if (h <= frame.offsetHeight) return;
      frame.style.height = h + 'px';
      grew();
    };
    addEventListener('message', (e) => {
      if (e.source !== frame.contentWindow || typeof e.data?.height !== 'number') return;
      frame.told = true;
      size(e.data.height);
    });
    frame.addEventListener('load', () => setTimeout(() => { if (!frame.told) size(380); }, 600));
    frame.src = view.dataset.url + '?open=1&framed=1';
    const card = make('div', 'sheet-of');
    card.append(frame);
    view.append(card);
  }

  // --------------------------------------------------------- files, lazily
  function decode(bytes) {
    try { return new TextDecoder('utf-8', { fatal: true }).decode(bytes); } catch { return new TextDecoder('windows-1251').decode(bytes); }
  }
  async function load(view) {
    const { show: kind, url, name } = view.dataset;
    if (kind === 'html') { page(view); grew(); return; }
    const say = make('p', 'hint', T('Loading…'));
    view.replaceChildren(say);
    grew();
    try {
      const res = await fetch(url);
      if (!res.ok) throw new Error(res.status);
      const text = decode(await res.arrayBuffer());
      if (kind === 'diff') view.replaceChildren(...diff(text).children);
      else {
        const [head, ...rows] = parse(text);
        if (!rows.length) { view.remove(); return; }
        const wide = Math.max(head.length, ...rows.slice(0, 1000).map((r) => r.length));
        view.replaceChildren(grid(Array.from({ length: wide }, (_, i) => head[i] || ''), rows, name));
      }
    } catch {
      view.replaceChildren(button(T('Did not load. Try again'), () => load(view)));
    }
    grew();
  }
  const near = new IntersectionObserver((seen) => {
    for (const { target, isIntersecting } of seen) if (isIntersecting) { near.unobserve(target); load(target); }
  }, { rootMargin: '500px' });

  /** Makes the most of messages that are on the page already. */
  function all(items) {
    for (const li of items) {
      const text = li.querySelector?.('.text');
      if (text?.querySelector('pre, table')) {
        raw.set(text, text.innerText);
        for (const pre of text.querySelectorAll('pre')) {
          const code = pre.textContent;
          if (pre.querySelector('.language-diff, .language-patch') || isDiff(code)) { pre.replaceWith(diff(code)); continue; }
          const box = make('div', 'code-box');
          pre.replaceWith(box);
          box.append(pre, button(T('Copy'), (b) => copy(b, code.replace(/\n$/, ''))));
        }
        for (const table of text.querySelectorAll(':scope > table, blockquote table, li table')) {
          const rows = [...table.querySelectorAll('tbody tr')];
          if (rows.length < 5) continue;
          const cells = (tr) => [...tr.children].map((td) => td.textContent.trim());
          const box = make('div', 'view');
          table.before(box);
          box.append(grid(cells(table.querySelector('thead tr')), rows.map(cells), T('Table'), rows));
          table.remove();
        }
      }
      for (const view of li.querySelectorAll?.('.view[data-show]:empty') || []) {
        if (Number(view.dataset.size) > AUTO) view.append(button(view.dataset.show === 'csv' ? T('Show the table') : T('Show'), () => load(view)));
        else near.observe(view);
      }
    }
  }
  return {
    all,
    /** The text of a message as it was sent. */
    text: (el) => raw.get(el) ?? el.innerText,
    onGrow: (fn) => { grew = fn; },
  };
})();
