// Shared behaviour for every study page: navigation, code tabs, steppers,
// and remembering what you have finished.  No libraries, no build step.
(function () {
  const PAGES = [
    ['index', 'Start here'],
    ['explorer', 'Flow Explorer'],
    ['approach', 'How I approached it'],
    ['blockchain', 'Blockchain'],
    ['network', 'The network'],
    ['storage', 'Storage'],
    ['services', 'Messages & sites'],
    ['codec', 'Middle-out'],
    ['languages', 'Python · Go · Rust'],
    ['ops', 'Run, test, ship'],
  ];
  const store = {
    get(key, fallback) { try { const v = localStorage.getItem('study:' + key); return v === null ? fallback : JSON.parse(v); } catch (e) { return fallback; } },
    set(key, value) { try { localStorage.setItem('study:' + key, JSON.stringify(value)); } catch (e) {} },
  };
  window.study = { store };
  const here = document.body.dataset.page;
  const done = store.get('done', {});

  // ---- top navigation
  const nav = document.createElement('nav');
  nav.className = 'topnav';
  nav.innerHTML = '<div class="inner"><a class="brand" href="index.html">study<b>/</b>notes</a>' +
    PAGES.map(([id, label]) => `<a class="page${id === here ? ' here' : ''}${done[id] ? ' done' : ''}" href="${id}.html">${label}</a>`).join('') + '</div>';
  document.body.prepend(nav);
  const current = nav.querySelector('.here');
  if (current) current.scrollIntoView({ inline: 'center', block: 'nearest' });

  // ---- footer: mark as understood, previous / next
  const at = PAGES.findIndex(p => p[0] === here);
  const main = document.querySelector('main');
  if (main && at >= 0) {
    const foot = document.createElement('div');
    foot.className = 'pagefoot';
    const prev = PAGES[at - 1], next = PAGES[at + 1];
    foot.innerHTML =
      (prev ? `<a href="${prev[0]}.html">← ${prev[1]}</a>` : '<span></span>') +
      `<label><input type="checkbox" ${done[here] ? 'checked' : ''}> I understand this page</label>` +
      (next ? `<a href="${next[0]}.html">${next[1]} →</a>` : '<span></span>');
    foot.querySelector('input').onchange = e => {
      done[here] = e.target.checked; store.set('done', done);
      current.classList.toggle('done', e.target.checked);
    };
    main.append(foot);
  }

  // ---- code boxes.  Source lives in <script type="text/plain"> so that
  // characters like < and & need no escaping.  A .langs group becomes tabs.
  const clean = text => {
    const lines = text.replace(/^\n+|\s+$/g, '').split('\n');
    const indent = Math.min(...lines.filter(l => l.trim()).map(l => l.match(/^ */)[0].length));
    return lines.map(l => l.slice(indent)).join('\n');
  };
  function copyButton(getText) {
    const b = document.createElement('button');
    b.className = 'copy'; b.textContent = 'copy';
    b.onclick = async () => { try { await navigator.clipboard.writeText(getText()); b.textContent = 'copied'; } catch (e) { b.textContent = 'select + Ctrl+C'; } setTimeout(() => b.textContent = 'copy', 1500); };
    return b;
  }
  const groups = [];
  document.querySelectorAll('.langs').forEach(group => {
    const items = [...group.querySelectorAll('script[type="text/plain"]')].map(s => ({ lang: s.dataset.lang, file: s.dataset.file || '', why: s.dataset.why || '', code: clean(s.textContent) }));
    const box = document.createElement('div'); box.className = 'codebox';
    const bar = document.createElement('div'); bar.className = 'bar'; bar.setAttribute('role', 'tablist');
    const file = document.createElement('span'); file.className = 'file';
    const pre = document.createElement('pre'), why = document.createElement('div'); why.className = 'why';
    const show = lang => {
      const item = items.find(i => i.lang === lang) || items[0];
      bar.querySelectorAll('button[role=tab]').forEach(b => b.setAttribute('aria-selected', b.textContent === item.lang));
      pre.textContent = item.code; file.textContent = item.file;
      why.innerHTML = item.why; why.style.display = item.why ? '' : 'none';
    };
    items.forEach(item => {
      const b = document.createElement('button'); b.setAttribute('role', 'tab'); b.textContent = item.lang;
      b.onclick = () => { store.set('lang', item.lang); groups.forEach(g => g(item.lang)); };  // switch every box on the page
      bar.append(b);
    });
    bar.append(file, copyButton(() => pre.textContent));
    box.append(bar, pre, why);
    group.replaceWith(box);
    groups.push(show);
  });
  const preferred = store.get('lang', 'Python');
  groups.forEach(g => g(preferred));

  document.querySelectorAll('script.code[type="text/plain"]').forEach(s => {
    const box = document.createElement('div'); box.className = 'codebox';
    const bar = document.createElement('div'); bar.className = 'bar';
    const file = document.createElement('span'); file.className = 'file'; file.style.marginLeft = '6px'; file.textContent = s.dataset.file || '';
    const pre = document.createElement('pre'); pre.textContent = clean(s.textContent);
    const spacer = document.createElement('span'); spacer.style.marginLeft = 'auto';
    bar.append(file, spacer, copyButton(() => pre.textContent));
    box.append(bar, pre);
    s.replaceWith(box);
  });

  // ---- steppers: reveal one step at a time
  document.querySelectorAll('ol.stepper').forEach(list => {
    const steps = [...list.children];
    let shown = 1;
    const row = document.createElement('div'); row.className = 'row';
    const next = document.createElement('button'); next.className = 'btn primary';
    const all = document.createElement('button'); all.className = 'btn'; all.textContent = 'Show all';
    const reset = document.createElement('button'); reset.className = 'btn'; reset.textContent = 'Start over';
    const render = () => {
      steps.forEach((li, i) => li.classList.toggle('shown', i < shown));
      next.textContent = shown < steps.length ? `Next step (${shown}/${steps.length})` : 'That is all of them';
      next.disabled = shown >= steps.length;
    };
    next.onclick = () => { shown++; render(); steps[shown - 1].scrollIntoView({ block: 'nearest', behavior: 'smooth' }); };
    all.onclick = () => { shown = steps.length; render(); };
    reset.onclick = () => { shown = 1; render(); };
    row.append(next, all, reset);
    list.after(row);
    render();
  });

  // ---- checklists that remember their state: <ul class="todo" data-key="...">
  document.querySelectorAll('ul.todo').forEach(list => {
    const key = 'todo:' + list.dataset.key, state = store.get(key, {});
    [...list.children].forEach((li, i) => {
      const box = document.createElement('input'); box.type = 'checkbox'; box.checked = !!state[i]; box.style.marginRight = '8px';
      box.onchange = () => { state[i] = box.checked; store.set(key, state); };
      li.style.listStyle = 'none'; li.prepend(box);
    });
    list.style.paddingLeft = '4px';
  });
})();
