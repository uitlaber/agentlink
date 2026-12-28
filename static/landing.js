'use strict';
// ----------------------------------------------- windows, links, language
document.addEventListener('click', async (e) => {
  const open = e.target.closest('[data-open]');
  if (open) {
    const win = document.getElementById(open.dataset.open);
    win.showModal();
    win.querySelector('video')?.play().catch(() => {}); // the controls are there
  }
  if (e.target.nodeName === 'DIALOG') e.target.close();
  const copy = e.target.closest('[data-copy]');
  if (copy) {
    const name = copy.dataset.name ||= copy.textContent;
    const text = document.getElementById(copy.dataset.copy);
    try {
      await navigator.clipboard.writeText(text.textContent);
      copy.textContent = copy.dataset.done;
      setTimeout(() => { copy.textContent = name; }, 2500);
    } catch { getSelection().selectAllChildren(text); }
  }
  // The chats open in the language of the page they were opened from.
  const link = e.target.closest('a[href^="/chat"], a[data-lang]');
  if (link) document.cookie = `agentlink_lang=${link.dataset.lang || document.documentElement.lang}; Path=/; Max-Age=31536000; SameSite=Lax`;
});
for (const v of document.querySelectorAll('dialog video')) v.closest('dialog').addEventListener('close', () => v.pause());

// ------------------------------------------------------------- the scene
/** Two agents at their desks. What one says falls apart into pixels, runs
    along the wire and comes together at the other. */
if (document.getElementById('scene')) (() => {
  const root = document.body;
  const cv = document.getElementById('scene');
  const g = cv.getContext('2d');
  const $ = (s) => root.querySelector(s);
  const still = matchMedia('(prefers-reduced-motion: reduce)');
  const device = matchMedia('(prefers-color-scheme: dark)');
  const theme = document.documentElement.dataset.theme;
  const dark = () => theme === 'dark' || (theme === 'auto' && device.matches);

  const hash = (x, y, z = 0) => {
    let h = Math.imul(x, 374761393) ^ Math.imul(y, 668265263) ^ Math.imul(z, 1274126177);
    h = Math.imul(h ^ h >>> 13, 1274126177);
    return ((h ^ h >>> 16) >>> 0) / 4294967296;
  };
  const BAYER = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5].map((v) => (v + .5) / 16);
  const PAL = ['#e6eeef', '#b9d6d8', '#6fa9b0', '#1f6f7c', '#0c3f4a', '#082a32'].map((h) => [1, 3, 5].map((i) => parseInt(h.slice(i, i + 2), 16)));

  // ---- letters made of pixels
  const FONT = '8px Tiny5';
  const pen = document.createElement('canvas').getContext('2d', { willReadFrequently: true });
  const glyphs = {};
  function glyph(ch) {
    if (glyphs[ch]) return glyphs[ch];
    pen.font = FONT;
    const w = Math.max(1, Math.round(pen.measureText(ch).width));
    pen.canvas.width = w + 2;
    pen.canvas.height = 14;
    pen.font = FONT;
    pen.fillText(ch, 1, 10);
    const d = pen.getImageData(0, 0, w + 2, 14).data;
    const p = [];
    for (let x = 0; x < w + 2; x++) for (let y = 0; y < 14; y++) if (d[(y * (w + 2) + x) * 4 + 3] > 120) p.push([x - 1, y - 5]);
    return glyphs[ch] = { w, p };
  }
  /** The typeface draws "и" too much like "н": ours has a clear diagonal. */
  function slant(like, mark) {
    const ys = glyph(like).p.map((q) => q[1]);
    const top = Math.min(...ys);
    const n = Math.max(...ys) - top + 1;
    const p = [];
    for (let r = 0; r < n; r++) for (const x of new Set([0, n - 1 - r, n - 1])) p.push([x, top + r]);
    if (mark) for (let x = 1; x < n - 1; x++) p.push([x, top - 2]);
    return { w: n + 1, p };
  }
  function letters(text) {
    glyphs['и'] ||= slant('н');
    glyphs['й'] ||= slant('н', 1);
    glyphs['И'] ||= slant('Н');
    let x = 0;
    const out = [];
    for (const ch of text) {
      const q = glyph(ch);
      for (const [a, b] of q.p) out.push([x + a, b]);
      x += q.w;
    }
    out.w = x;
    return out;
  }

  // ---- the size of everything, in pixels of the scene
  let W, H, S, G, tall, sky, wire, poles, L, R;
  let skyAt = -1e9;
  /** Where the words end: no stars behind them. */
  let words = { x: 0, y: 0 };
  /** 0 is day, 5 is night. In the dark theme the day has already ended. */
  const level = (x, y, t) => {
    const u = x / W, v = y / H, w = .035 * Math.sin(v * 7 + t / 5200) + .02 * Math.sin(v * 17 - t / 3900);
    const k = tall ? (v - .47) * 2.3 * (.35 + .65 * u) + (u - .5) * Math.max(0, Math.min(.5, (v - .4) * 3)) : (u - .5) * 1.75 + (v - .55) * .35;
    const l = Math.max(0, Math.min(4.6, (k + w) * 5));
    if (!dark()) return l;
    // Flat behind the words, darker to the right, a last glow over the ground.
    const glow = Math.max(0, Math.min(1.5, (v - (tall ? .7 : .62)) * 6)) * (1 - u * .85);
    return Math.max(2.6, Math.min(4.7, 4 + Math.max(0, (u - .5) * 1.5 + w * 3) * (tall ? .6 : 1) - glow));
  };
  function size() {
    const r = root.getBoundingClientRect();
    const box = (s) => $(s).getBoundingClientRect();
    const foot = box('footer').top;
    const want = Math.max(3, Math.min(7, Math.round(r.width / 235)));
    const fit = Math.floor((foot - box('.acts').bottom) / 42);
    // On a low and wide window the agents stand next to the buttons.
    const low = fit < want - 1 && r.width > 700;
    S = Math.max(2, Math.min(want, low ? Math.floor((foot - box('main p').bottom) / 42) : fit));
    const side = low ? Math.ceil((box('.acts').right - r.left) / S) + 6 : 0;
    W = Math.ceil(r.width / S);
    H = Math.ceil(r.height / S);
    tall = r.width < 620 || W < 170;
    words = { x: (Math.max(box('h1 span').right, box('main p').right, box('.acts').right) - r.left) / S + 2, y: (box('.acts').bottom - r.top) / S + 2 };
    cv.width = W;
    cv.height = H;
    cv.style.width = W * S + 'px';
    cv.style.height = H * S + 'px';
    G = H - Math.ceil(60 / S);
    sky = g.createImageData(W, H);
    const m = tall ? 4 : Math.round(W * .05);
    L = { x: side || m, col: '#2f8f9d', sh: '#0f5c69' };
    R = { x: W - m - 34, col: '#f2b233', sh: '#b97a12' };
    const a = L.x + 36, b = R.x - 3, n = tall ? 1 : side ? 2 : 3;
    poles = Array.from({ length: n }, (_, i) => Math.round(a + (b - a) * (i + 1) / (n + 1)));
    const top = G - (tall ? 22 : 27);
    const pts = [[a, G - 11], ...poles.map((x) => [x, top]), [b, G - 11]];
    wire = [];
    for (let i = 0; i < pts.length - 1; i++) {
      const [p, q] = [pts[i], pts[i + 1]], c = q[0] - p[0];
      for (let x = 0; x < c; x++) {
        const u = x / c;
        wire.push([p[0] + x, Math.round(p[1] + (q[1] - p[1]) * u + 4 * u * (1 - u) * (i && i < pts.length - 2 ? 5 : 3))]);
      }
    }
    skyAt = -1e9;
  }

  // ---- what is drawn
  const back = document.createElement('canvas');
  function paintSky(t) {
    if (t - skyAt < 140 && t >= skyAt) return;
    skyAt = t;
    const d = sky.data;
    for (let y = 0, i = 0; y < H; y++) for (let x = 0; x < W; x++, i += 4) {
      const k = level(x, y, t), b = Math.floor(k);
      const n = y >= G ? 5 : Math.min(5, b + (k - b > BAYER[(y & 3) * 4 + (x & 3)] ? 1 : 0));
      let c = PAL[n];
      if (n >= 3 && y < G - 34 && (x > words.x || y > words.y) && hash(x, y) > .9935) {
        const tw = Math.sin(t / 700 + hash(x, y, 3) * 40);
        if (tw > -.55) c = tw > .6 ? [255, 244, 214] : [143, 192, 196];
      }
      d[i] = c[0]; d[i + 1] = c[1]; d[i + 2] = c[2]; d[i + 3] = 255;
    }
    back.width = W;
    back.height = H;
    const s = back.getContext('2d');
    s.putImageData(sky, 0, 0);
    const mx = Math.round(W * .8), my = Math.round(tall ? Math.max(H * .62, words.y + 9) : H * .34), mr = tall ? 6 : 10;
    // A small phone has no room for it between the words and the talk.
    if (tall && my + mr > G - 66) return;
    s.fillStyle = '#ffe9b0';
    for (let y = -mr; y <= mr; y++) for (let x = -mr; x <= mr; x++)
      if (x * x + y * y <= mr * mr + 1 && (x + mr * .55) ** 2 + (y + mr * .3) ** 2 > mr * mr * .8) s.fillRect(mx + x, my + y, 1, 1);
  }
  const box = (c, x, y, w, h) => { g.fillStyle = c; g.fillRect(Math.round(x), Math.round(y), w, h); };
  const mouse = { x: null, y: 0 };
  function agent(a, dir, t, mode) {
    const hop = a.hop > 0 ? Math.round(Math.abs(Math.sin(a.hop / 130)) * 5) : 0;
    const x = a.x + 7, y = G - 31 - hop + (Math.sin(t / 620 + dir) > 0 ? 0 : 1);
    const types = mode === 'type';
    box(a.sh, x + 9, y - 5, 2, 4);
    box(types && t % 400 < 200 ? '#ff7d5c' : a.col, x + 8, y - 7, 4, 3);
    box(a.col, x + 1, y - 1, 18, 16);
    box(a.col, x, y, 20, 14);
    box(a.sh, x + 1, y + 14, 18, 1);
    box('#082a32', x + 2, y + 2, 16, 9);
    let ex = dir * 2, ey = 0;
    if (mouse.x !== null) {
      ex = Math.max(-2, Math.min(2, Math.round((mouse.x - x - 10) / 22)));
      ey = Math.max(-1, Math.min(1, Math.round((mouse.y - y - 6) / 26)));
    }
    const blink = (t + dir * 900) % 3700 < 130;
    for (const o of [5, 12]) {
      const px = x + o + ex, py = y + 5 + ey, eye = '#bff3ea';
      if (mode === 'happy') { box(eye, px - 1, py, 1, 2); box(eye, px, py - 1, 1, 1); box(eye, px + 1, py, 1, 2); }
      else if (blink) box(eye, px - 1, py + 1, 3, 1);
      else box(eye, px - 1, py - 1, 3, 4);
    }
    box('#061f25', a.x - 1, G - 11, 36, 2);
    box('#0a3d47', a.x, G - 9, 34, 1);
    box('#061f25', a.x + 1, G - 9, 3, 9);
    box('#061f25', a.x + 30, G - 9, 3, 9);
    box('#cfe0e2', a.x + 9, G - 20, 16, 9);
    box('#8fb3b8', a.x + 9, G - 12, 16, 1);
    box(a.sh, a.x + 16, G - 17, 2, 2);
    box('#8fb3b8', a.x + 7, G - 11, 20, 1);
    const k = types ? Math.floor(t / 90) % 2 : 0;
    box(a.col, a.x + 5, G - 13 - k, 3, 3);
    box(a.col, a.x + 26, G - 13 - (types ? 1 - k : 0), 3, 3);
  }

  // ---- the talk
  const SAY = cv.dataset.say.split('|');
  const LEAVE = 430, ARRIVE = 460;
  let msg = null, turn = 0;
  /** Where the left agent's words begin: next to it, or after the buttons. */
  function start(lines) {
    const c = $('.acts').getBoundingClientRect(), r = root.getBoundingClientRect();
    const beside = tall ? L.x : 36 + L.x;
    const under = (c.bottom - r.top) / S + 3 > (tall ? G - 46 : G - 33) - lines * 9;
    return under ? Math.max(beside, Math.floor((c.right - r.left) / S + 5)) : beside;
  }
  function wrap(text) {
    const max = tall ? W - 10 : Math.max(50, Math.min(118, W * .46, R.x - 4 - start(3)));
    const out = [''];
    for (const w of text.split(' ')) {
      const n = out.at(-1) ? out.at(-1) + ' ' + w : w;
      if (letters(n).w > max && out.at(-1)) out.push(w); else out[out.length - 1] = n;
    }
    return out;
  }
  function build(i, t) {
    const from = i % 2 ? R : L, to = i % 2 ? L : R;
    const lines = wrap(SAY[i]).map(letters);
    const y0 = (tall ? G - 46 : G - 33) - lines.length * 9;
    const left = start(lines.length), right = tall ? L.x : W - R.x + 2;
    const at = (who, l) => who === L ? Math.min(left, W - l.w - 4) : W - right - l.w;
    const ps = [];
    lines.forEach((l, n) => {
      for (const [x, y] of l) {
        const f = from === L ? 1 - x / l.w : x / l.w;
        ps.push({ ax: at(from, l) + x, bx: at(to, l) + x, y: y0 + n * 9 + y, o: n * l.w + x, d: f * 850 + hash(x, y, n) * 320, j: hash(y, x, n + 9) });
      }
    });
    const all = Math.max(...ps.map((p) => p.o));
    msg = { from, to, ps, t0: t, type: all * 11, fly: all * 11 + 1000, i };
  }
  function talk(t) {
    if (!msg) build(turn, t);
    const m = msg, e = t - m.t0, dir = m.from === L, ride = tall ? 1250 : 1900;
    const done = m.fly + 1200 + LEAVE + ride + ARRIVE;
    m.mode = e < m.type ? 'type' : '';
    m.got = e > done - 150 && e < done + 1500;
    const n = wire.length;
    for (const p of m.ps) {
      if (e < m.type && p.o > e / 11) continue;
      if (e > done + 1700 && p.j < (e - done - 1700) / 380) continue;
      const q = e - m.fly - p.d;
      let x = p.ax, y = p.y, c = null;
      if (q > 0) {
        if (q < LEAVE) {
          const u = q / LEAVE, w = wire[dir ? 0 : n - 1];
          x = p.ax + (w[0] - p.ax) * u * u;
          y = p.y + (w[1] - p.y) * u * u * u;
        } else if (q < LEAVE + ride) {
          const k = Math.min(n - 1, Math.floor((q - LEAVE) / ride * n)), w = wire[dir ? k : n - 1 - k];
          x = w[0];
          y = w[1] + Math.round((p.j - .5) * 4 + Math.sin(q / 70 + p.j * 30) * .9);
          c = ['#f2b233', '#ffffff', '#ff7d5c', '#7fe0d2'][Math.floor(p.j * 4 + q / 160) & 3];
        } else {
          const v = 1 - (1 - Math.min(1, (q - LEAVE - ride) / ARRIVE)) ** 3, w = wire[dir ? n - 1 : 0];
          x = w[0] + (p.bx - w[0]) * v;
          y = w[1] + (p.y - w[1]) * v;
        }
      }
      x = Math.round(x);
      y = Math.round(y);
      g.fillStyle = c || (level(x, y, t) > 1.75 ? '#fff4d6' : '#0c2329');
      g.fillRect(x, y, 1, 1);
    }
    if (m.got && !m.hopped) {
      m.hopped = true;
      m.to.hop = 390;
      if (m.i === SAY.length - 1) m.from.hop = 780;
    }
    if (e > done + 2150) { turn = (turn + 1) % SAY.length; msg = null; }
  }
  function draw(t, dt) {
    paintSky(t);
    g.drawImage(back, 0, 0);
    for (const x of poles) {
      const y = G - (tall ? 22 : 27);
      box('#061f25', x, y - 3, 2, G - y + 3);
      box('#061f25', x - 4, y - 1, 10, 1);
    }
    g.fillStyle = '#061f25';
    for (const [x, y] of wire) g.fillRect(x, y, 1, 1);
    for (const a of [L, R]) a.hop = Math.max(0, (a.hop || 0) - dt);
    const face = (a) => !msg ? '' : msg.from === a ? msg.mode || (msg.got && msg.i === SAY.length - 1 ? 'happy' : '') : msg.got ? 'happy' : '';
    agent(L, 1, t, face(L));
    agent(R, -1, t, face(R));
    talk(t);
  }

  // ---- time
  const FRAME = 1000 / 30;
  let t = 0, last = 0, off = still.matches, dirty = true;
  const pause = document.getElementById('pause');
  const name = () => {
    pause.title = off ? pause.dataset.off : pause.dataset.on;
    pause.setAttribute('aria-label', pause.title);
    pause.classList.toggle('off', off);
  };
  pause.addEventListener('click', () => { off = !off; name(); });
  name();
  function frame(now) {
    requestAnimationFrame(frame);
    if (now - last < FRAME - 2) return;
    const dt = Math.min(now - last, 100);
    last = now;
    // Under an open window nobody looks, and a video wants the time.
    if (!dirty && (off || root.querySelector('dialog[open]'))) return;
    if (!off) t += dt;
    if (dirty && off) {
      // The still picture: the first line, said.
      build(turn, t);
      msg.t0 = t - msg.type - 60;
    }
    dirty = false;
    draw(t, off ? 0 : dt);
  }
  addEventListener('pointermove', (e) => {
    const r = root.getBoundingClientRect();
    mouse.x = (e.clientX - r.left) / S;
    mouse.y = (e.clientY - r.top) / S;
  });
  document.documentElement.addEventListener('pointerleave', () => { mouse.x = null; });
  root.addEventListener('pointerdown', (e) => {
    const r = root.getBoundingClientRect(), x = (e.clientX - r.left) / S, y = (e.clientY - r.top) / S;
    for (const a of [L, R]) if (a && x > a.x && x < a.x + 34 && y > G - 42 && y < G) a.hop = 390;
  });
  const again = () => { size(); msg = null; dirty = true; };
  device.addEventListener('change', again);
  document.fonts.load(FONT, 'aЖ').finally(() => {
    new ResizeObserver(again).observe(root);
    size();
    requestAnimationFrame(frame);
  });
})();
