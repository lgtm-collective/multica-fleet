// Skills page: loads a skill into a CodeMirror 6 editor with a live rendered preview, saves with
// Ctrl/Cmd+S or the Save button. The editor bundle is /static/skills-editor.js (FleetEditor).
(function () {
  var root = document.querySelector('[data-skills]');
  if (!root) return;
  // draggable divider between explorer and editor (like VS Code); width is remembered
  (function () {
    var bar = root.querySelector('[data-skills-resizer]');
    if (!bar) return;
    var KEY = 'skills-tree-width', MIN = 180;
    function apply(w) {
      w = Math.max(MIN, Math.min(w, root.clientWidth - 320));
      root.style.setProperty('--tree-w', w + 'px');
      return w;
    }
    try { var saved = parseInt(localStorage.getItem(KEY), 10); if (saved) apply(saved); } catch (e) {}
    function store(w) { try { localStorage.setItem(KEY, String(Math.round(w))); } catch (e) {} }
    bar.addEventListener('pointerdown', function (ev) {
      ev.preventDefault();
      bar.setPointerCapture(ev.pointerId);
      bar.classList.add('dragging'); document.body.classList.add('resizing');
      var left = root.getBoundingClientRect().left;
      function move(e) { apply(e.clientX - left); }
      function up(e) {
        bar.classList.remove('dragging'); document.body.classList.remove('resizing');
        bar.removeEventListener('pointermove', move); bar.removeEventListener('pointerup', up);
        store(apply(e.clientX - left));
      }
      bar.addEventListener('pointermove', move); bar.addEventListener('pointerup', up);
    });
    bar.addEventListener('keydown', function (ev) {
      if (ev.key !== 'ArrowLeft' && ev.key !== 'ArrowRight') return;
      var cur = root.querySelector('.skills-tree').getBoundingClientRect().width;
      store(apply(cur + (ev.key === 'ArrowRight' ? 16 : -16)));
    });
  })();
  var set = root.dataset.set, skill = root.dataset.skill, csrf = root.dataset.csrf;
  if (!set || !skill) return;
  if (root.dataset.mode === 'shared') {
    var source = root.querySelector('[data-skills-shared-source]');
    var sharedPreview = root.querySelector('[data-skills-shared-preview]');
    if (source && sharedPreview && window.FleetEditor) {
      sharedPreview.innerHTML = FleetEditor.renderMarkdown(source.textContent || '');
    }
    return;
  }
  var status = root.querySelector('[data-skills-status]');
  var save = root.querySelector('[data-skills-save]');
  var preview = root.querySelector('[data-skills-preview]');
  var saved = '', current = '', view = null, timer = null;
  var url = '/skills/sets/' + encodeURIComponent(set) + '/skills/' + encodeURIComponent(skill);

  function dirty() {
    var d = current !== saved;
    save.disabled = !d;
    status.textContent = d ? 'Unsaved changes' : 'Saved';
  }
  // The front matter is shown as a small table, the rest as markdown.
  function render(text) {
    var m = /^---\n([\s\S]*?)\n---\n?/.exec(text);
    var html = '';
    if (m) {
      html += '<table class="skills-meta">' + m[1].split('\n').map(function (l) {
        var i = l.indexOf(':');
        if (i < 1) return '';
        var tr = document.createElement('tr'), a = document.createElement('th'), b = document.createElement('td');
        a.textContent = l.slice(0, i).trim(); b.textContent = l.slice(i + 1).trim();
        tr.appendChild(a); tr.appendChild(b);
        return tr.outerHTML;
      }).join('') + '</table>';
      text = text.slice(m[0].length);
    }
    preview.innerHTML = html + FleetEditor.renderMarkdown(text);
  }
  function onChange(text) {
    current = text; dirty();
    clearTimeout(timer);
    timer = setTimeout(function () { render(text); }, 120);
  }
  function doSave() {
    if (current === saved) return;
    var body = current;
    status.textContent = 'Saving…';
    fetch(url, { method: 'PUT', headers: { 'X-CSRF-Token': csrf, 'Content-Type': 'text/plain; charset=utf-8' }, body: body })
      .then(function (r) {
        if (!r.ok) return r.text().then(function (t) { throw new Error(t || r.statusText); });
        saved = body; dirty();
      })
      .catch(function (e) { status.textContent = 'Not saved: ' + e.message; });
  }
  save.addEventListener('click', doSave);
  window.addEventListener('beforeunload', function (e) { if (current !== saved) { e.preventDefault(); e.returnValue = ''; } });

  fetch(url, { headers: { Accept: 'text/plain' } })
    .then(function (r) { if (!r.ok) throw new Error(r.statusText); return r.text(); })
    .then(function (text) {
      saved = current = text;
      view = FleetEditor.createEditor({
        parent: root.querySelector('[data-skills-source]'),
        doc: text, onChange: onChange, onSave: doSave,
      });
      render(text); dirty();
    })
    .catch(function (e) { status.textContent = 'Could not load the skill: ' + e.message; });
})();

// Explorer tree: VS Code style inline "new set / new skill / rename / delete" (the server routes are plain POST forms).
(function () {
  var root = document.querySelector('[data-skills]');
  if (!root) return;
  var body = root.querySelector('.tree-body');
  var formTpl = root.querySelector('[data-tree-form-tpl]');
  var postTpl = root.querySelector('[data-tree-post-tpl]');
  var selected = root.dataset.set || '';
  var enc = encodeURIComponent;

  function mark() {
    root.querySelectorAll('.tree-set').forEach(function (d) { d.classList.toggle('selected', d.dataset.setName === selected); });
  }
  mark();
  function cancel() { root.querySelectorAll('.tree-input-row').forEach(function (f) { f.remove(); }); }
  function inlineInput(host, where, action, value, cls) {
    cancel();
    var f = formTpl.content.firstElementChild.cloneNode(true);
    f.action = action;
    if (cls) f.classList.add(cls);
    var i = f.querySelector('input[name=name]');
    i.value = value || '';
    i.placeholder = where;
    host(f);
    i.focus(); i.select();
    i.addEventListener('keydown', function (e) { if (e.key === 'Escape') { e.preventDefault(); cancel(); } });
    i.addEventListener('blur', function () { setTimeout(function () { if (f.isConnected && !i.value) f.remove(); }, 120); });
    f.addEventListener('submit', function (e) { if (!f.checkValidity()) { e.preventDefault(); f.reportValidity(); } });
  }
  function newSet() {
    inlineInput(function (f) { body.insertBefore(f, body.firstChild); var m = body.querySelector('[data-tree-empty]'); if (m) m.hidden = true; }, 'New skill set name', '/skills/sets', '', 'top');
    body.scrollTop = 0;
  }
  function newSkill(set) {
    var d = set ? root.querySelector('.tree-set[data-set-name="' + CSS.escape(set) + '"]') : null;
    if (!d) { var h = root.querySelector('.tree-head'); h.classList.add('nudge'); newSet(); return; }
    d.open = true; selected = set; mark();
    inlineInput(function (f) { d.appendChild(f); }, 'New skill name', '/skills/sets/' + enc(set) + '/skills');
  }
  function post(action, confirmMsg) {
    if (confirmMsg && !window.confirm(confirmMsg)) return;
    var f = postTpl.content.firstElementChild.cloneNode(true);
    f.action = action; root.appendChild(f); f.submit();
  }

  root.addEventListener('click', function (e) {
    var t = e.target.closest('button, a, summary');
    if (!t || !root.contains(t)) return;
    var d = t.closest('.tree-set');
    if (t.matches('[data-tree-new-set]')) return newSet();
    if (t.matches('[data-tree-upload]')) {
      var dlg = document.getElementById('skills-upload');
      if (!dlg) return;
      var sel = dlg.querySelector('[data-upload-set]');
      if (sel && selected) sel.value = selected;
      if (typeof dlg.showModal === 'function' && !dlg.open) dlg.showModal();
      return;
    }
    if (t.matches('[data-tree-new-skill]')) return newSkill(selected);
    if (t.matches('[data-tree-collapse]')) { root.querySelectorAll('.tree-set').forEach(function (x) { x.open = false; }); return; }
    if (d && t.matches('[data-tree-add]')) { e.preventDefault(); return newSkill(d.dataset.setName); }
    if (d && t.matches('[data-tree-rename]')) {
      e.preventDefault();
      var s = d.dataset.setName, sum = d.querySelector('summary');
      return inlineInput(function (f) { f.style.marginLeft = '.75rem'; sum.insertAdjacentElement('afterend', f); d.open = true; }, 'Rename set', '/skills/sets/' + enc(s) + '/rename', s);
    }
    if (d && t.matches('[data-tree-delete]')) {
      e.preventDefault();
      var n = d.dataset.setName;
      return post('/skills/sets/' + enc(n) + '/delete', 'Delete the skill set ' + n + ' and all its skills?');
    }
    if (t.tagName === 'SUMMARY' && d) { selected = d.dataset.setName; mark(); }
  });
})();

// Upload dialog: at least one markdown file or a folder must be chosen.
(function () {
  var form = document.querySelector('[data-skill-upload-form]');
  if (!form) return;
  form.addEventListener('submit', function (e) {
    var inputs = form.querySelectorAll('input[name=files]');
    var any = false;
    inputs.forEach(function (i) { if (i.files && i.files.length) any = true; });
    if (!any) {
      e.preventDefault();
      window.alert('Choose a markdown file, a folder or a ZIP file to upload.');
    }
  });
})();
