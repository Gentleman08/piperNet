// Flow Explorer engine.  Reads window.FLOWS (explorer-data.js) and renders a
// step-through view: diagram, details panel and message table.  No libraries.
(function () {
  const { FLOWS, LAYERS, TYPES, GLYPHS, LANGS } = window;
  const $ = id => document.getElementById(id);
  const esc = s => String(s).replace(/[&<>"]/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]));
  const save = (k, v) => { try { localStorage.setItem('explorer:' + k, v); } catch (e) {} };
  const load = (k, d) => { try { return localStorage.getItem('explorer:' + k) || d; } catch (e) { return d; } };
  const W = 800, H = 420;

  let flow, beats, msgs, pos = 0, playing = false, timer = null, anim = null;
  let view = load('view', 'map'), speed = +load('speed', '1'), mode = 'auto', selected = null, filter = 'all';

  // ------------------------------------------------------------ flow setup
  function open(id, stepIndex) {
    flow = FLOWS.find(f => f.id === id) || FLOWS[0];
    beats = []; msgs = [];
    let t = 0;
    flow.steps.forEach((step, s) => {
      beats.push({ step: s });
      (step.msgs || []).forEach(m => {
        const local = !m.to || m.to === m.from;
        t += m.fail ? 0.27 : local ? 0.002 : 0.02 + ((msgs.length * 37) % 60) / 1000;
        const msg = Object.assign({ n: msgs.length + 1, step: s, t, local }, m);
        msgs.push(msg); beats.push({ step: s, msg });
      });
    });
    pos = 0; mode = 'auto'; selected = null; stop();
    if (stepIndex !== undefined) pos = beats.findIndex(b => b.step === stepIndex && !b.msg) + 1;
    if (location.hash.slice(1) !== flow.id) history.replaceState(null, '', '#' + flow.id);
    save('flow', flow.id);
    document.title = flow.title + ' · Flow Explorer';
    drawList(); render(true);
  }
  const beat = () => beats[pos - 1] || null;
  const stepNow = () => (beat() ? beat().step : -1);
  const shown = () => beats.slice(0, pos).filter(b => b.msg).map(b => b.msg);

  // ------------------------------------------------------------ rendering
  function render(fresh) {
    const cur = beat(), s = stepNow(), list = shown();
    // step strip
    $('strip').innerHTML = flow.steps.map((st, i) =>
      `<button data-step="${i}" class="${i < s ? 'done' : i === s ? 'cur' : ''}"><span class="n">${i + 1}</span><span style="min-width:0"><b class="up">${esc(st.title)}</b><small>${esc(st.sub)}</small></span></button>`).join('');
    const curBtn = $('strip').querySelector('.cur'); if (curBtn) curBtn.scrollIntoView({ inline: 'nearest', block: 'nearest' });
    // layer indicator
    const names = LAYERS[flow.project], layer = s >= 0 ? flow.steps[s].layer : flow.layer;
    $('layers').innerHTML = `<span class="lbl up">Layer</span>` + names.map((n, i) => `<span class="l ${i === layer ? 'on' : ''}" title="${esc(n)}">${i === layer ? esc(n) : i + 1}</span>`).join('');
    drawMap(cur, list, fresh);
    drawSeq(list);
    drawTable(list, cur);
    drawDetail(cur, s);
    // caption
    const cap = cur ? (cur.msg ? `<span class="dot" style="background:var(--c-${cur.msg.type})"></span><span><b>#${cur.msg.n}</b> ${esc(cur.msg.info)}</span>` : `<span><b class="up">Step ${s + 1}: ${esc(flow.steps[s].title)}</b> · ${esc(flow.steps[s].sub)}</span>`) : `<span>${esc(flow.sub)} Press <b>Play</b> or <b>Step</b>.</span>`;
    $('caption').innerHTML = cap;
    $('play').textContent = playing ? '❚❚ Pause' : pos >= beats.length ? '↺ Replay' : '▶ Play';
    $('step').disabled = pos >= beats.length; $('prev').disabled = pos === 0;
  }

  // Which actors have taken part so far, and what state each is in.
  function actorState(list, s) {
    const seen = new Set(), state = {};
    list.forEach(m => { seen.add(m.from); if (m.to) seen.add(m.to); });
    flow.steps.forEach((st, i) => { if (i <= s) { (st.show || []).forEach(a => seen.add(a)); Object.assign(state, st.state || {}); } });
    return { seen, state };
  }

  function drawMap(cur, list, fresh) {
    const s = stepNow(), { seen, state } = actorState(list, s), at = Object.fromEntries(flow.actors.map(a => [a.id, a]));
    const links = new Map();
    list.forEach(m => { if (!m.local) links.set([m.from, m.to].sort().join('|'), m); });
    const hot = cur && cur.msg && !cur.msg.local ? [cur.msg.from, cur.msg.to].sort().join('|') : '';
    let h = `<svg viewBox="0 10 ${W} ${H + 10}" role="img" aria-label="Diagram of ${esc(flow.title)}"><defs><pattern id="grid" width="40" height="40" patternUnits="userSpaceOnUse"><path d="M40 0H0V40" fill="none" stroke="var(--grid)" stroke-width="1"/></pattern></defs><rect width="${W}" height="${H + 20}" fill="url(#grid)"/>`;
    if (pos === 0) flow.actors.forEach((a, i) => flow.actors.slice(i + 1).forEach(b => { if (msgs.some(m => !m.local && ((m.from === a.id && m.to === b.id) || (m.from === b.id && m.to === a.id)))) h += `<line class="link" x1="${a.x}" y1="${a.y}" x2="${b.x}" y2="${b.y}"/>`; }));
    links.forEach((m, key) => { const a = at[m.from], b = at[m.to]; h += `<line class="link ${key === hot ? 'hot' : ''}" x1="${a.x}" y1="${a.y}" x2="${b.x}" y2="${b.y}" ${key === hot ? `style="stroke:var(--c-${cur.msg.type})"` : ''}/>`; });
    flow.actors.forEach(a => {
      const live = cur && cur.msg && (cur.msg.from === a.id || cur.msg.to === a.id);
      const cls = ['actor', pos > 0 && !seen.has(a.id) ? 'off' : '', live ? 'live' : '', state[a.id] || ''].join(' ');
      h += `<g class="${cls}" transform="translate(${a.x},${a.y})"><circle r="40" fill="var(--panel)" stroke="var(--line)"/><g class="glyph" transform="translate(-31,-31) scale(1.3)" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">${GLYPHS[a.kind] || GLYPHS.server}</g>` +
        `<text y="59" text-anchor="middle" font-size="15" font-weight="600">${esc(a.name)}</text><text class="sub" y="76" text-anchor="middle" font-size="12.5">${esc(state[a.id] === 'down' ? 'OFFLINE' : a.sub || '')}</text></g>`;
    });
    h += `<g id="pkt"></g></svg>`;
    $('map').innerHTML = h;
    cancelAnimationFrame(anim);
    if (!cur || !cur.msg || fresh) return;
    const m = cur.msg, a = at[m.from], b = at[m.to || m.from], pkt = $('map').querySelector('#pkt'), col = `var(--c-${m.fail ? 'fail' : m.type})`;
    const dur = 650 / speed, t0 = performance.now();
    const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
    (function tick(now) {
      const k = reduce ? 1 : Math.min(1, (now - t0) / dur), e = k < 0.5 ? 2 * k * k : 1 - Math.pow(-2 * k + 2, 2) / 2;
      if (m.local) pkt.innerHTML = `<circle cx="${a.x}" cy="${a.y}" r="${40 + 14 * e}" fill="none" stroke="${col}" stroke-width="2.5" opacity="${1 - e * 0.7}"/>`;
      else {
        const x = a.x + (b.x - a.x) * e, y = a.y + (b.y - a.y) * e, stopAt = m.fail ? 0.82 : 1;
        const px = a.x + (b.x - a.x) * Math.min(e, stopAt), py = a.y + (b.y - a.y) * Math.min(e, stopAt);
        pkt.innerHTML = `<circle cx="${px}" cy="${py}" r="7" fill="${col}"/><circle cx="${px}" cy="${py}" r="12" fill="none" stroke="${col}" opacity="0.4"/>` +
          (m.fail && e >= stopAt ? `<path d="M${px - 8} ${py - 8}l16 16m0-16-16 16" stroke="var(--c-fail)" stroke-width="3"/>` : '');
        void x; void y;
      }
      if (k < 1) anim = requestAnimationFrame(tick);
    })(t0);
  }

  function drawSeq(list) {
    const cols = flow.actors, cw = Math.max(130, Math.floor(760 / cols.length)), width = 110 + cols.length * cw, rowH = 34;
    const xOf = id => 110 + cols.findIndex(a => a.id === id) * cw + cw / 2;
    let y = 46, body = '', lastStep = -1;
    list.forEach(m => {
      if (m.step !== lastStep) { lastStep = m.step; body += `<line x1="0" x2="${width}" y1="${y - 4}" y2="${y - 4}" stroke="var(--line)"/><text x="8" y="${y + 12}" font-size="10" fill="var(--dim)" letter-spacing="1">STEP ${m.step + 1} · ${esc(flow.steps[m.step].title.toUpperCase())}</text>`; y += 26; }
      const col = `var(--c-${m.fail ? 'fail' : m.type})`, x1 = xOf(m.from), label = esc(m.info.length > 58 ? m.info.slice(0, 56) + '…' : m.info);
      if (m.local) body += `<path d="M${x1} ${y}h26v14h-22" fill="none" stroke="${col}" stroke-width="1.6"/><path d="M${x1 + 4} ${y + 14}l6-4v8z" fill="${col}"/><text x="${x1 + 32}" y="${y + 11}" font-size="11" fill="var(--ink)">${label}</text>`;
      else {
        const x2 = xOf(m.to), dir = x2 > x1 ? 1 : -1, half = Math.min(m.info.length, 57) * 3.4, end = m.fail ? x1 + (x2 - x1) * 0.8 : x2;
        body += `<line x1="${x1}" x2="${end - dir * 6}" y1="${y + 12}" y2="${y + 12}" stroke="${col}" stroke-width="1.6" ${m.type === 'reply' ? 'stroke-dasharray="5 4"' : ''}/>` +
          (m.fail ? `<path d="M${end - 5} ${y + 7}l10 10m0-10-10 10" stroke="${col}" stroke-width="2"/>` : `<path d="M${end} ${y + 12}l${-dir * 8}-5v10z" fill="${col}"/>`) +
          `<text x="${Math.max(30 + half, Math.min(width - half - 6, (x1 + x2) / 2))}" y="${y + 6}" text-anchor="middle" font-size="11" fill="var(--ink)">${label}</text>`;
      }
      body += `<circle cx="14" cy="${y + 12}" r="9" fill="${col}"/><text x="14" y="${y + 15.5}" text-anchor="middle" font-size="9.5" font-weight="700" fill="#06130d">${m.n}</text>`;
      y += rowH;
    });
    const height = Math.max(y + 30, 300);
    const heads = cols.map(a => `<text x="${xOf(a.id)}" y="16" text-anchor="middle" font-size="12" font-weight="600" fill="var(--ink)">${esc(a.name)}</text><text x="${xOf(a.id)}" y="31" text-anchor="middle" font-size="10" fill="var(--dim)">${esc(a.sub || '')}</text><line x1="${xOf(a.id)}" x2="${xOf(a.id)}" y1="38" y2="${height}" stroke="var(--line)" stroke-dasharray="3 5"/>`).join('');
    $('seqwrap').innerHTML = `<svg width="${width}" height="${height}" style="min-width:100%;font-family:var(--mono)">${heads}${body}</svg>` + (list.length ? '' : '<div class="empty">Nothing has happened yet. Press Step.</div>');
    $('seqwrap').scrollTop = $('seqwrap').scrollHeight;
  }

  function drawTable(list, cur) {
    const used = [...new Set(msgs.map(m => m.type))];
    $('legend').innerHTML = used.map(t => `<span><i class="dot" style="background:var(--c-${t})"></i>${esc(TYPES[t])}</span>`).join('');
    if (!list.length) { $('t-body').innerHTML = '<div class="empty">Nothing on the wire yet.</div>'; return; }
    const name = id => { const a = flow.actors.find(x => x.id === id); return a ? a.name : id; };
    let rows = '', last = -1;
    list.forEach(m => {
      if (m.step !== last) { last = m.step; rows += `<tr class="sep"><td colspan="7" class="up">Step ${m.step + 1} · ${esc(flow.steps[m.step].title)}</td></tr>`; }
      rows += `<tr data-n="${m.n}" class="${cur && cur.msg === m ? 'cur' : ''} ${selected === m ? 'sel' : ''} ${m.fail ? 'fail' : ''}"><td><span class="num" style="background:var(--c-${m.fail ? 'fail' : m.type})">${m.n}</span></td><td>${m.t.toFixed(3)}s</td><td>${esc(name(m.from))}</td><td>${m.local ? '<span style="color:var(--dim)">(itself)</span>' : esc(name(m.to))}</td><td class="up" style="font-size:11.5px">${esc(TYPES[m.type])}</td><td class="info">${esc(m.info)}</td><td>${esc(m.size || '')}</td></tr>`;
    });
    $('t-body').innerHTML = `<table><thead><tr><th>NO.</th><th>TIME</th><th>FROM</th><th>TO</th><th>KIND</th><th>WHAT HAPPENS</th><th>DATA</th></tr></thead><tbody>${rows}</tbody></table>`;
    const row = $('t-body').querySelector('tr.cur') || $('t-body').querySelector('tbody tr:last-child');
    if (row) row.scrollIntoView({ block: 'nearest' });
  }

  const facts = list => list && list.length ? '<dl>' + list.map(([k, v]) => `<dt>${esc(k)}</dt><dd>${v}</dd>`).join('') + '</dl>' : '';
  const codes = (list, project) => list ? '<div class="codes"><div class="step up" style="color:var(--dim)">Where it is in the code</div>' + LANGS[project].map((l, i) => list[i] ? `<div class="lang"><b>${l}</b><span>${esc(list[i])}</span></div>` : '').join('') + '</div>' : '';
  function drawDetail(cur, s) {
    const badge = `<span class="badge up ${flow.project === 'blockchain' ? 'bc' : 'pn'}">${flow.project === 'blockchain' ? 'simple-blockchain' : 'PiperNet'}</span>`;
    let title = 'Overview', body;
    if (mode === 'msg' && selected) {
      const m = selected, name = id => flow.actors.find(a => a.id === id).name;
      title = 'Message details';
      body = `<div class="step up">Message ${m.n} of ${msgs.length} · step ${m.step + 1}</div><h3 class="up" style="color:var(--c-${m.fail ? 'fail' : m.type})">${esc(TYPES[m.type])}</h3><p class="subt">${esc(name(m.from))} ${m.local ? 'working on its own' : '→ ' + esc(name(m.to))}</p><p>${esc(m.info)}</p>` +
        facts([['Kind', esc(TYPES[m.type])], ['Time', m.t.toFixed(3) + ' s (illustrative)']].concat(m.size ? [['Data', esc(m.size)]] : [], m.fail ? [['Outcome', '<span style="color:var(--c-fail)">failed</span>']] : [], m.detail || [])) + (m.why ? `<div class="ops"><b class="up">Why</b>${m.why}</div>` : '');
    } else if (s < 0 || mode === 'overview') {
      body = `<div class="step up">${flow.steps.length} steps · ${msgs.length} messages</div><h3 class="up">${esc(flow.title)}</h3><p class="subt">${esc(flow.sub)}</p><p>${flow.summary}</p>` + facts(flow.facts) + (flow.ops ? `<div class="ops"><b class="up">What you know it as</b>${flow.ops}</div>` : '');
    } else {
      const st = flow.steps[s];
      title = 'Step details';
      body = `<div class="step up">Step ${s + 1} of ${flow.steps.length}</div><h3 class="up">${esc(st.title)}</h3><p class="subt">${esc(st.sub)}</p><p>${st.text}</p>` + facts(st.facts) + codes(st.code, flow.project) + (st.ops ? `<div class="ops"><b class="up">For your day job</b>${st.ops}</div>` : '');
    }
    $('d-title').innerHTML = esc(title) + badge;
    $('d-back').style.display = s >= 0 && mode !== 'overview' ? '' : 'none';
    $('d-back').textContent = mode === 'msg' ? '‹ Step' : '‹ Overview';
    $('d-body').innerHTML = body; $('d-body').scrollTop = 0;
  }

  // ------------------------------------------------------------ playback
  function go(to) { pos = Math.max(0, Math.min(beats.length, to)); mode = 'auto'; selected = null; render(); }
  function stop() { playing = false; clearTimeout(timer); }
  function tick() {
    if (!playing) return;
    if (pos >= beats.length) { stop(); render(); return; }
    go(pos + 1); playing = true; render();
    const b = beat();
    timer = setTimeout(tick, (b.msg ? 1050 : 1500) / speed);
  }
  function toggle() { if (playing) { stop(); render(); } else { if (pos >= beats.length) pos = 0; playing = true; tick(); } }

  // ------------------------------------------------------------ flow list + search
  function drawList() {
    const groups = [['blockchain', 'simple-blockchain'], ['pipernet', 'PiperNet']];
    $('list').innerHTML = groups.filter(g => filter === 'all' || filter === g[0]).map(([p, label]) => `<h4 class="up">${label}</h4>` + FLOWS.filter(f => f.project === p).map(f => `<button data-flow="${f.id}" class="${flow && f.id === flow.id ? 'cur' : ''}"><b>${esc(f.title)}</b><small>${esc(f.sub)}</small></button>`).join('')).join('');
    document.querySelectorAll('#drawer [data-filter]').forEach(b => b.classList.toggle('on', b.dataset.filter === filter));
  }
  function drawer(openIt) { $('drawer').classList.toggle('open', openIt); $('scrim').classList.toggle('open', openIt); $('menu').setAttribute('aria-expanded', openIt); if (openIt) drawList(); }
  function search() {
    const q = $('q').value.trim().toLowerCase(), box = $('results');
    if (!q) { box.style.display = 'none'; return; }
    const hits = [];
    FLOWS.forEach(f => {
      if ((f.title + ' ' + f.sub).toLowerCase().includes(q)) hits.push({ f, label: f.title, sub: f.sub });
      f.steps.forEach((st, i) => { if ((st.title + ' ' + st.sub).toLowerCase().includes(q)) hits.push({ f, step: i, label: st.title, sub: `${f.title} · step ${i + 1}` }); });
    });
    box.innerHTML = hits.slice(0, 12).map((h, i) => `<button data-flow="${h.f.id}" ${h.step !== undefined ? `data-step="${h.step}"` : ''} class="${i === 0 ? 'cur' : ''}"><b>${esc(h.label)}</b><small>${esc(h.sub)}</small></button>`).join('') || '<div class="empty">No matching flow or step.</div>';
    box.style.display = 'block';
  }
  function pick(el) { if (!el) return; $('q').value = ''; $('results').style.display = 'none'; drawer(false); open(el.dataset.flow, el.dataset.step !== undefined ? +el.dataset.step : undefined); }

  // ------------------------------------------------------------ wiring
  $('play').onclick = toggle;
  $('step').onclick = () => { stop(); go(pos + 1); };
  $('prev').onclick = () => { stop(); go(pos - 1); };
  $('reset').onclick = () => { stop(); go(0); };
  $('speed').value = String(speed);
  $('speed').onchange = e => { speed = +e.target.value; save('speed', speed); };
  $('strip').onclick = e => { const b = e.target.closest('[data-step]'); if (b) { stop(); go(beats.findIndex(x => x.step === +b.dataset.step && !x.msg) + 1); } };
  $('t-body').onclick = e => { const r = e.target.closest('tr[data-n]'); if (!r) return; stop(); selected = msgs[+r.dataset.n - 1]; mode = 'msg'; render(true); };
  $('d-back').onclick = () => { if (mode === 'msg') { mode = 'auto'; selected = null; } else mode = 'overview'; render(true); };
  function setView(v) { view = v; save('view', v); $('map').style.display = v === 'map' ? '' : 'none'; $('seqwrap').style.display = v === 'seq' ? 'block' : 'none'; $('v-map').classList.toggle('on', v === 'map'); $('v-seq').classList.toggle('on', v === 'seq'); $('caption').style.display = v === 'map' ? '' : 'none'; }
  $('v-map').onclick = () => setView('map'); $('v-seq').onclick = () => setView('seq');
  $('menu').onclick = () => drawer(true); $('close').onclick = $('scrim').onclick = () => drawer(false);
  $('drawer').onclick = e => { const f = e.target.closest('[data-filter]'); if (f) { filter = f.dataset.filter; drawList(); } pick(e.target.closest('[data-flow]')); };
  $('q').oninput = search;
  $('q').onkeydown = e => { if (e.key === 'Enter') pick($('results').querySelector('button')); if (e.key === 'Escape') { $('q').value = ''; search(); $('q').blur(); } };
  $('results').onclick = e => pick(e.target.closest('[data-flow]'));
  $('keys').onclick = () => $('help').classList.toggle('open');
  function theme(t) { document.documentElement.dataset.theme = t; save('theme', t); }
  theme(load('theme', matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark'));
  $('theme').onclick = () => theme(document.documentElement.dataset.theme === 'light' ? 'dark' : 'light');
  document.addEventListener('keydown', e => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') { e.preventDefault(); $('q').focus(); return; }
    if (e.key === 'Escape') { drawer(false); $('help').classList.remove('open'); return; }
    if (/INPUT|SELECT|TEXTAREA/.test(document.activeElement.tagName)) return;
    if (e.key === ' ') { e.preventDefault(); toggle(); }
    else if (e.key === 'ArrowRight') { stop(); go(pos + 1); }
    else if (e.key === 'ArrowLeft') { stop(); go(pos - 1); }
    else if (e.key.toLowerCase() === 'r') { stop(); go(0); }
    else if (e.key.toLowerCase() === 'm') setView(view === 'map' ? 'seq' : 'map');
  });
  window.addEventListener('hashchange', () => { const id = location.hash.slice(1); if (flow && id !== flow.id && FLOWS.some(f => f.id === id)) open(id); });
  setView(view);
  open(location.hash.slice(1) || load('flow', FLOWS[0].id));
})();
