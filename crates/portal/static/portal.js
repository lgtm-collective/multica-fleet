// multica-fleet portal: dialogs, confirmations and the agent profile collision check.
// Loaded as a file: the CSP allows no inline scripts.
(function () {
  'use strict';

  // --- loading states and timeouts ---------------------------------------------------------------
  // Everything that waits for the server shows a spinner and gives up with a visible error after a
  // timeout: fetch() calls (fetchHtml), htmx requests (htmx-config timeout + the events below),
  // and page loads after a click or a form submit (progress bar, busy button, "still waiting").
  var SPINNER = '<span class="spinner" aria-hidden="true"></span>';

  function fetchHtml(url, ms) {
    var ctl = typeof AbortController === 'function' ? new AbortController() : null;
    var timer = ctl ? setTimeout(function () { ctl.abort(); }, ms) : null;
    return fetch(url, { credentials: 'same-origin', headers: { 'Accept': 'text/html' }, signal: ctl ? ctl.signal : undefined })
      .then(function (r) {
        clearTimeout(timer);
        return r.ok ? r.text() : Promise.reject(new Error('the server answered ' + r.status));
      }, function (err) {
        clearTimeout(timer);
        throw new Error(err && err.name === 'AbortError'
          ? 'timed out after ' + Math.round(ms / 1000) + ' s' : 'the portal is not reachable');
      });
  }

  function errorBox(message, retry) {
    var box = document.createElement('div');
    box.className = 'alert alert-error load-error';
    box.setAttribute('role', 'alert');
    var p = document.createElement('p');
    p.textContent = message;
    box.appendChild(p);
    if (retry) {
      var b = document.createElement('button');
      b.type = 'button';
      b.className = 'secondary';
      b.textContent = 'Retry';
      b.addEventListener('click', retry);
      box.appendChild(b);
    }
    return box;
  }

  // htmx: a one-shot load is replaced by the error (with Retry); a poll keeps its last content and
  // shows the error above it until the next answer replaces both.
  function htmxFailed(e) {
    var elt = e.detail.elt;
    var target = e.detail.target || elt;
    var msg;
    if (e.type === 'htmx:timeout') msg = (elt.getAttribute('data-timeout-message') || 'The server did not answer in time.') + ' (timed out)';
    else if (e.type === 'htmx:sendError') msg = 'The portal is not reachable.';
    else msg = 'Loading failed: the server answered ' + (e.detail.xhr ? e.detail.xhr.status : '?') + '.';
    var old = target.querySelector('.load-error');
    if (old) old.remove();
    target.querySelectorAll('.loading').forEach(function (l) { l.remove(); });
    if (elt.hasAttribute('data-poll')) {
      target.insertBefore(errorBox(msg + ' Retrying…'), target.firstChild);
    } else {
      target.innerHTML = '';
      target.appendChild(errorBox(msg, function () { window.location.reload(); }));
    }
  }
  ['htmx:timeout', 'htmx:sendError', 'htmx:responseError'].forEach(function (n) { document.addEventListener(n, htmxFailed); });

  // page loads: a progress bar while the next page loads, a note if the server takes long
  var SLOW_MS = 20000;
  function startProgress() {
    if (document.querySelector('.page-progress')) return;
    var bar = document.createElement('div');
    bar.className = 'page-progress';
    bar.setAttribute('role', 'progressbar');
    bar.setAttribute('aria-label', 'Loading');
    document.body.appendChild(bar);
    bar.dataset.timer = String(setTimeout(function () {
      var note = document.createElement('div');
      note.className = 'slow-note alert alert-error';
      note.setAttribute('role', 'alert');
      note.textContent = 'The server has not answered for ' + SLOW_MS / 1000 + ' s. It may be timing out; you can wait or reload.';
      document.body.appendChild(note);
    }, SLOW_MS));
  }
  function stopProgress() {
    document.querySelectorAll('.page-progress').forEach(function (b) { clearTimeout(Number(b.dataset.timer)); b.remove(); });
    document.querySelectorAll('.slow-note').forEach(function (n) { n.remove(); });
    document.querySelectorAll('button.busy').forEach(function (b) { b.classList.remove('busy'); b.removeAttribute('aria-busy'); });
    document.querySelectorAll('form[data-submitting]').forEach(function (f) { delete f.dataset.submitting; });
  }
  // back/forward cache: the page comes back as it was left
  window.addEventListener('pageshow', stopProgress);

  document.addEventListener('click', function (e) {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    var a = e.target.closest && e.target.closest('a[href]');
    if (!a || a.target || a.hasAttribute('download')) return;
    var href = a.getAttribute('href');
    if (href.charAt(0) !== '/' || href.indexOf('/static/') === 0) return;
    startProgress();
  });

  // Buttons with data-copy="<selector>" copy that element's text (machine log); the label
  // confirms for a moment. Fallback for plain-http portals without the clipboard API.
  document.addEventListener('click', function (e) {
    var b = e.target.closest && e.target.closest('[data-copy]');
    if (!b) return;
    var src = document.querySelector(b.getAttribute('data-copy'));
    if (!src) return;
    var text = src.textContent;
    var label = b.dataset.label || (b.dataset.label = b.textContent);
    var done = function (ok) {
      b.textContent = ok ? 'Copied \u2713' : 'Copy failed';
      setTimeout(function () { b.textContent = label; }, 2500);
    };
    var fallback = function () {
      var t = document.createElement('textarea');
      t.value = text; t.setAttribute('readonly', ''); t.style.position = 'fixed'; t.style.opacity = '0';
      document.body.appendChild(t); t.select();
      var ok = false;
      try { ok = document.execCommand('copy'); } catch (_) {}
      t.remove(); done(ok);
    };
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(text).then(function () { done(true); }, fallback);
    } else fallback();
  });

  function openDialog(id) {
    var d = document.getElementById(id);
    if (d && typeof d.showModal === 'function' && !d.open) {
      d.showModal();
      var wizard = d.querySelector('form[data-wizard]');
      if (wizard) createStep(wizard, 1);
      d.querySelectorAll('[data-models]').forEach(function (box) {
        if (box.dataset.loaded !== '1') loadModels(box);
      });
      var first = d.querySelector('input:not([type=hidden]), select, textarea');
      if (first) first.focus();
    }
    return d;
  }

  document.addEventListener('click', function (e) {
    var opener = e.target.closest('[data-open-dialog]');
    if (opener) {
      e.preventDefault();
      var d = openDialog(opener.getAttribute('data-open-dialog'));
      if (d && d.hasAttribute('data-load')) startLoading(d);
      if (d && d.hasAttribute('data-live')) startLive(d);
      return;
    }
    var closer = e.target.closest('[data-close-dialog]');
    if (closer) {
      e.preventDefault();
      var dialog = closer.closest('dialog');
      if (dialog) dialog.close();
    }
  });

  // Dialogs with data-load="<url>" (agent activity) fetch their content while open, every 5 s.
  // The answer is server-rendered, escaped HTML of the portal itself.
  function startLoading(d) {
    if (d.dataset.loading === '1') return;
    d.dataset.loading = '1';
    var target = d.querySelector('[data-load-target]') || d;
    var tick = function () {
      if (!d.open) { d.dataset.loading = ''; return; }
      fetchHtml(d.getAttribute('data-load'), 15000)
        .then(function (html) {
          var atBottom = target.scrollTop + target.clientHeight >= target.scrollHeight - 20;
          target.innerHTML = html;
          if (atBottom) target.scrollTop = target.scrollHeight;
        })
        .catch(function (err) {
          var old = target.querySelector('.load-error');
          if (old) old.remove();
          target.querySelectorAll('.loading').forEach(function (l) { l.remove(); });
          target.insertBefore(errorBox('Could not load the activity: ' + err.message + '. Retrying…'), target.firstChild);
        })
        .then(function () { setTimeout(tick, 5000); });
    };
    tick();
  }

  // Elements with data-live="<url>" (the agent detail Activity tab) follow a read-only
  // Server-Sent Events stream while visible. Everything is inserted with textContent; the stream
  // is closed when the tab is hidden (or a dialog closes) and restarted when it is opened again.
  function stopLive(d) {
    if (d._live) { d._live.close(); d._live = null; }
    var tabs = d.querySelector('[data-live-runs]');
    var panes = d.querySelector('[data-live-panes]');
    var empty = d.querySelector('[data-live-empty]');
    var status = d.querySelector('[data-live-status]');
    if (tabs) { tabs.textContent = ''; tabs.hidden = true; }
    if (panes) panes.textContent = '';
    if (empty) { empty.hidden = false; empty.textContent = 'Connecting…'; }
    d._runs = null; d._shown = null;
    if (status) status.textContent = 'Read-only. Streams while this tab is open.';
  }
  function startLive(d) {
    if (d._live) return;
    var tabs = d.querySelector('[data-live-runs]');
    var panes = d.querySelector('[data-live-panes]');
    var tpl = d.querySelector('template[data-live-pane]');
    var empty = d.querySelector('[data-live-empty]');
    var status = d.querySelector('[data-live-status]');
    var follow = d.querySelector('[data-live-follow]');
    var es = new EventSource(d.getAttribute('data-live'), { withCredentials: true });
    d._live = es;
    var runs = {};      // task id -> pane element
    d._runs = runs; d._shown = null;
    var note = function (t) { if (status) status.textContent = t; };
    var span = function (cls, text) {
      var e = document.createElement('span');
      e.className = cls; e.textContent = text; return e;
    };
    var svg = function (tag, attrs) {
      var e = document.createElementNS('http://www.w3.org/2000/svg', tag);
      Object.keys(attrs).forEach(function (k) { e.setAttribute(k, attrs[k]); });
      return e;
    };
    // One pane (head, context meter, console) per run; a sub-tab button picks the visible one.
    var show = function (id) {
      d._shown = id;
      Object.keys(runs).forEach(function (k) { runs[k].hidden = k !== id; });
      Array.prototype.forEach.call(tabs.children, function (b) {
        var on = b.getAttribute('data-run') === id;
        b.classList.toggle('active', on);
        b.setAttribute('aria-selected', on ? 'true' : 'false');
      });
    };
    var pane = function (id) {
      if (runs[id]) return runs[id];
      var frag = tpl.content.cloneNode(true);
      var p = frag.firstElementChild;
      p.hidden = true;
      panes.appendChild(frag);
      runs[id] = p;
      return p;
    };
    es.addEventListener('open', function () { note('Live · read-only'); });
    es.addEventListener('error', function () { note('Reconnecting…'); });
    es.addEventListener('problem', function (e) { note(JSON.parse(e.data)); });
    es.addEventListener('runs', function (e) {
      var list = JSON.parse(e.data);
      var ids = list.map(function (r) { return r.task; });
      Object.keys(runs).forEach(function (k) {
        if (ids.indexOf(k) < 0) { runs[k].remove(); delete runs[k]; }
      });
      tabs.textContent = '';
      list.forEach(function (r) {
        pane(r.task);
        var b = document.createElement('button');
        b.type = 'button'; b.setAttribute('role', 'tab');
        b.setAttribute('data-run', r.task);
        b.appendChild(span('state state-' + r.state, ''));
        b.appendChild(document.createTextNode(' ' + r.label));
        b.addEventListener('click', function () { show(r.task); });
        tabs.appendChild(b);
      });
      tabs.hidden = list.length < 2;
      if (empty) { empty.hidden = list.length > 0; empty.textContent = 'No runs yet.'; }
      // keep the picked run; otherwise the newest (first) one
      if (list.length && (!d._shown || !runs[d._shown])) show(list[0].task);
      else show(d._shown);
    });
    es.addEventListener('head', function (e) {
      var h = JSON.parse(e.data);
      var head = pane(h.task).querySelector('[data-live-head]');
      head.textContent = '';
      head.appendChild(span('state state-' + h.state, h.state));
      head.appendChild(span('activity-what', h.what));
      if (h.when) head.appendChild(span('hint', h.when));
      if (h.status) head.appendChild(span('tag', h.status));
    });
    // context window meter of a running task (null hides it): the markup of _context.html
    es.addEventListener('context', function (e) {
      var m = JSON.parse(e.data);
      var ctxBox = pane(m.task).querySelector('[data-live-context]');
      var c = m.view;
      ctxBox.textContent = '';
      ctxBox.hidden = !c;
      if (!c) return;
      var box = document.createElement('div');
      box.className = 'ctx';
      var top = document.createElement('div');
      top.className = 'ctx-head';
      top.appendChild(span('ctx-label', 'Context'));
      top.appendChild(span('ctx-value', c.value + (c.percent != null ? ' · ' + c.percent + ' %' : '')));
      box.appendChild(top);
      if (c.percent != null) {
        var mt = document.createElement('progress');
        mt.className = 'meter' + (c.level ? ' ' + c.level : '');
        mt.max = 100; mt.value = c.percent; mt.textContent = c.percent + ' %';
        box.appendChild(mt);
      }
      if (c.line) {
        var g = svg('svg', { 'class': 'sparkline ctx-spark', viewBox: '0 0 200 40', preserveAspectRatio: 'none', role: 'img', 'aria-label': 'Context over this run' });
        g.appendChild(svg('path', { 'class': 'spark-area', d: c.area }));
        g.appendChild(svg('path', { 'class': 'spark-line', d: c.line, 'vector-effect': 'non-scaling-stroke' }));
        if (c.threshold_y) g.appendChild(svg('line', { 'class': 'ctx-threshold', x1: 0, x2: 200, y1: c.threshold_y, y2: c.threshold_y, 'vector-effect': 'non-scaling-stroke' }));
        box.appendChild(g);
      }
      if (c.note) {
        var n = document.createElement('div');
        n.className = 'hint ctx-note'; n.textContent = c.note;
        box.appendChild(n);
      }
      ctxBox.appendChild(box);
    });
    es.addEventListener('step', function (e) {
      var s = JSON.parse(e.data);
      var body = pane(s.task).querySelector('[data-live-body]');
      var row = document.createElement('div');
      row.className = 'step step-' + s.kind;
      if (s.label) row.appendChild(span('step-label', s.label));
      row.appendChild(span('step-body', s.body));
      body.appendChild(row);
      while (body.children.length > 1000) body.removeChild(body.firstChild);
      if (!follow || follow.checked) body.scrollTop = body.scrollHeight;
    });
    if (d.tagName === 'DIALOG') {
      d.addEventListener('close', function () { stopLive(d); }, { once: true });
    }
  }

  // When the model changes, rebuild the thinking/effort dropdown from that model's discovered
  // levels. Models without a thinking catalog hide the dropdown.
  function updateThinking(box, modelChanged) {
    var form = box.closest('form');
    var wrap = box.querySelector('[data-thinking-picker]');
    var sel = box.querySelector('select[name=thinking_level]');
    var modelSel = box.querySelector('select[name=model]');
    if (!wrap || !sel || !modelSel) return;
    var prev = sel.value;
    var opt = modelSel.options[modelSel.selectedIndex];
    var levels = [];
    try { levels = JSON.parse((opt && opt.getAttribute('data-thinking')) || '[]'); } catch (e) { levels = []; }
    sel.innerHTML = '';
    var empty = document.createElement('option');
    empty.value = '';
    empty.textContent = 'Default of the CLI';
    sel.appendChild(empty);
    if (!levels.length) {
      wrap.hidden = true;
      if (modelChanged && box.dataset.lastModel && box.dataset.lastModel !== modelSel.value) prev = '';
      if (prev) {
        var keep = document.createElement('option');
        keep.value = prev; keep.textContent = prev; keep.selected = true; sel.appendChild(keep);
      }
      box.dataset.lastModel = modelSel.value;
      return;
    }
    wrap.hidden = false;
    levels.forEach(function (l) {
      var o = document.createElement('option');
      o.value = l.value;
      o.textContent = l.label + (l.description ? ' — ' + l.description : '');
      sel.appendChild(o);
    });
    var known = levels.some(function (l) { return l.value === prev; });
    if (prev && known) {
      sel.value = prev;
    } else if (prev && !modelChanged) {
      var keep = document.createElement('option');
      keep.value = prev; keep.textContent = prev + ' (not offered by this model)'; keep.selected = true; sel.appendChild(keep);
    } else {
      sel.value = '';
    }
    box.dataset.lastModel = modelSel.value;
  }

  document.addEventListener('change', function (e) {
    if (!e.target.matches || !e.target.matches('.model-picker select[name=model]')) return;
    updateThinking(e.target.closest('[data-models]'), true);
  });

  // Agent forms: the model dropdown lists what the chosen CLI (runtime) offers. It is fetched when
  // the dialog opens and again whenever the CLI changes; the agent's current model stays selected
  // while its own CLI is picked.
  function selectedShared(form) {
    var sub = form && form.querySelector('select[data-subscription]');
    if (!sub) {
      var box = form && form.querySelector('[data-models]');
      return box ? (box.getAttribute('data-shared-fixed') || '') : '';
    }
    var v = sub.value || '';
    return v.indexOf('shared:') === 0 ? v.slice(7) : '';
  }

  // The picked personal subscription (its login decides which models it can use).
  function selectedSubscription(form) {
    var sub = form && form.querySelector('select[data-subscription]');
    if (!sub) {
      var box = form && form.querySelector('[data-models]');
      return box ? (box.getAttribute('data-subscription-id') || '') : '';
    }
    var v = sub.value || '';
    return v.indexOf('shared:') === 0 ? '' : v;
  }

  function loadModels(box) {
    var form = box.closest('form');
    var rt = form && form.querySelector('select[name=runtime_id]');
    var runtime = rt ? rt.value : box.dataset.runtime;
    var picked = box.querySelector('select[name=model]');
    var sameRuntime = runtime === box.dataset.runtime;
    var current = sameRuntime ? box.dataset.current : '';
    if (picked && picked.value && sameRuntime) current = picked.value;
    if (picked && !sameRuntime) {
      // Never leave the previous CLI's models in the dropdown (or submit one) while the new
      // CLI's list loads.
      picked.innerHTML = '';
      var def = document.createElement('option');
      def.value = '';
      def.textContent = 'Default of the CLI';
      picked.appendChild(def);
      picked.value = '';
      picked.disabled = true;
      box.dataset.runtime = runtime;
      updateThinking(box, true);
    }
    var shared = selectedShared(form);
    box.dataset.shared = shared;
    var subscription = selectedSubscription(form);
    box.dataset.loadedSubscription = subscription;
    var seq = String(Number(box.dataset.seq || 0) + 1);
    box.dataset.seq = seq;
    box.dataset.loaded = '1';
    var hint = box.querySelector('small');
    if (hint) { hint.className = 'hint loading'; hint.innerHTML = SPINNER + " Loading the CLI's models…"; }
    if (!runtime) {
      if (picked) picked.disabled = false;
      if (hint) { hint.className = 'hint'; hint.textContent = 'Pick a CLI first.'; }
      return;
    }
    var thinkingBox = form && form.querySelector('select[name=thinking_level]');
    var thinking = thinkingBox ? thinkingBox.value : (box.getAttribute('data-thinking-current') || '');
    var url = box.dataset.models + '&runtime=' + encodeURIComponent(runtime) + '&current=' + encodeURIComponent(current || '') + '&thinking=' + encodeURIComponent(thinking || '') + '&shared=' + encodeURIComponent(shared || '') + '&subscription=' + encodeURIComponent(subscription);
    fetchHtml(url, 25000)
      .then(function (html) { if (box.dataset.seq === seq) { box.innerHTML = html; } })
      .catch(function (err) {
        if (box.dataset.seq !== seq) return;
        box.dataset.loaded = '';
        var sel = box.querySelector('select[name=model]');
        if (sel) sel.disabled = false;
        var h = box.querySelector('small') || box.appendChild(document.createElement('small'));
        h.className = 'hint error';
        h.textContent = 'Model list unavailable: ' + err.message + '. ';
        var retry = document.createElement('button');
        retry.type = 'button';
        retry.className = 'link-button';
        retry.textContent = 'Retry';
        retry.addEventListener('click', function () { loadModels(box); });
        h.appendChild(retry);
      });
  }

  // Subscriptions belong to one CLI and a login-file subscription to one machine: the agent
  // form offers only those matching the picked CLI and the agent's machine.
  function filterSubscriptions(form) {
    var rt = form.querySelector('select[name=runtime_id]');
    var sub = form.querySelector('select[data-subscription]');
    if (!rt || !sub) return;
    var opt = rt.options[rt.selectedIndex];
    var provider = opt ? opt.getAttribute('data-provider') : '';
    var machineSelect = form.querySelector('select[data-machine-select]');
    var machine = machineSelect ? machineSelect.value : (form.getAttribute('data-agent-machine') || '');
    Array.prototype.forEach.call(sub.options, function (o) {
      var h = o.getAttribute('data-harness');
      var harnesses = h ? h.split(/\s+/) : [];
      var m = o.getAttribute('data-machine');
      var hide = (harnesses.length > 0 && harnesses.indexOf(provider) < 0) || (!!m && !!machine && m !== machine);
      o.hidden = hide;
      o.disabled = hide;
      if (hide && o.selected) sub.value = '';
    });
    // A group without any offered entry for this CLI/machine (e.g. shared providers for Claude) is not listed.
    Array.prototype.forEach.call(sub.querySelectorAll('optgroup'), function (g) {
      var any = Array.prototype.some.call(g.querySelectorAll('option'), function (o) { return !o.disabled; });
      g.hidden = !any;
      g.disabled = !any;
    });
    syncSubscriptionRequired(form);
  }

  // A required subscription dropdown keeps the submit button disabled until something is picked.
  function syncSubscriptionRequired(form) {
    var sub = form.querySelector('select[data-subscription][required]');
    var btn = form.querySelector('button[type=submit]');
    if (sub && btn) btn.disabled = !sub.value;
  }
  document.addEventListener('change', function (e) {
    if (e.target.matches && e.target.matches('select[data-subscription]')) syncSubscriptionRequired(e.target.closest('form'));
  });

  // New agent: the machine picker narrows the CLI dropdown to that machine's runtimes.
  function filterRuntimes(machineSelect) {
    var form = machineSelect.closest('form');
    var rt = form && form.querySelector('select[name=runtime_id]');
    if (!rt) return;
    var first = null;
    Array.prototype.forEach.call(rt.options, function (o) {
      var hide = o.getAttribute('data-machine') !== machineSelect.value;
      o.hidden = hide;
      o.disabled = hide;
      if (!hide && !first) first = o;
    });
    var cur = rt.options[rt.selectedIndex];
    if ((!cur || cur.disabled) && first) {
      rt.value = first.value;
      rt.dispatchEvent(new Event('change', { bubbles: true }));
    }
  }
  // Switching the subscription or shared provider changes which models fit.
  document.addEventListener('change', function (e) {
    if (!e.target.matches || !e.target.matches('select[data-subscription]')) return;
    var form = e.target.closest('form');
    var box = form && form.querySelector('[data-models]');
    if (box && (box.dataset.shared !== selectedShared(form) || box.dataset.loadedSubscription !== selectedSubscription(form))) loadModels(box);
  });

  document.addEventListener('change', function (e) {
    if (e.target.matches && e.target.matches('select[data-machine-select]')) {
      filterRuntimes(e.target);
      var form = e.target.closest('form');
      if (form) filterSubscriptions(form);
    }
  });

  document.addEventListener('change', function (e) {
    if (!e.target.matches || !e.target.matches('select[name=runtime_id]')) return;
    var form = e.target.closest('form');
    var box = form && form.querySelector('[data-models]');
    if (box) loadModels(box);
    if (form) { filterSubscriptions(form); checkCollisions(form); }
  });

  // New agent: two steps. Step 1 picks machine, CLI and subscription; Next reveals the rest (including name).
  function createStep(form, n) {
    form.dataset.step = String(n);
    form.querySelectorAll('[data-create-step]').forEach(function (el) {
      el.hidden = el.getAttribute('data-create-step') !== String(n);
    });
    var next = form.querySelector('[data-create-next]');
    var back = form.querySelector('[data-create-back]');
    var submit = form.querySelector('button[type=submit]');
    if (next) next.hidden = n !== 1;
    if (back) back.hidden = n !== 2;
    if (submit) submit.hidden = n !== 2;
    if (n === 1) syncSubscriptionRequired(form); else checkCollisions(form);
  }
  document.addEventListener('click', function (e) {
    var next = e.target.closest && e.target.closest('[data-create-next]');
    if (next) {
      var form = next.closest('form');
      var step = form && form.querySelector('[data-create-step="1"]');
      if (!form || !step) return;
      var valid = true;
      step.querySelectorAll('input, select, textarea').forEach(function (el) {
        if (!el.disabled && !el.checkValidity()) {
          el.reportValidity();
          valid = false;
        }
      });
      if (!valid) return;
      createStep(form, 2);
      var box = form.querySelector('[data-models]');
      if (box) loadModels(box);
      return;
    }
    if (e.target.closest && e.target.closest('[data-create-back]')) {
      var backForm = e.target.closest('form');
      if (backForm) createStep(backForm, 1);
    }
  });
  document.addEventListener('submit', function (e) {
    if (e.target.dataset && e.target.dataset.wizard === '1' && e.target.dataset.step !== '2') {
      e.preventDefault();
      var next = e.target.querySelector('[data-create-next]');
      if (next) next.click();
    }
  });

  // New subscription: only the picked CLI's credential block and the picked credential option
  // are shown and submitted.
  function showCredential(select) {
    var form = select.closest('form');
    form.querySelectorAll('[data-cred-for]').forEach(function (block) {
      var on = block.getAttribute('data-cred-for') === select.value;
      block.hidden = !on;
      block.querySelectorAll('input, textarea, select').forEach(function (el) { el.disabled = !on; });
      if (on) showCredOption(block);
    });
  }
  function showCredOption(block) {
    var form = block.closest('form');
    var cli = block.getAttribute('data-cred-for');
    var picked = form.querySelector('input[name=method_' + cli + ']:checked');
    var id = picked ? picked.value : '';
    block.querySelectorAll('[data-cred-option]').forEach(function (detail) {
      var on = detail.getAttribute('data-cred-option') === id;
      detail.hidden = !on;
      detail.querySelectorAll('input, textarea, select').forEach(function (el) {
        if (el.name && el.name.indexOf('method_') === 0) return;
        el.disabled = !on;
      });
    });
  }
  document.addEventListener('change', function (e) {
    if (e.target.matches && e.target.matches('select[data-auto-submit]')) {
      var form = e.target.form;
      if (form) {
        if (typeof form.requestSubmit === 'function') form.requestSubmit();
        else form.submit();
      }
      return;
    }
    if (e.target.matches && e.target.matches('select[data-harness-select]')) showCredential(e.target);
    if (e.target.matches && e.target.matches('input[type=radio][name^=method_]')) {
      showCredOption(e.target.closest('[data-cred-for]'));
    }
    if (e.target.matches && e.target.matches('select[data-login-machine]')) {
      var login = e.target.getAttribute('data-login-machine');
      var box = e.target.closest('.cred-detail');
      var a = box && box.querySelector('[data-login-link]');
      if (a) a.setAttribute('href', '/subscriptions/login?machine=' + encodeURIComponent(e.target.value) + '&login=' + encodeURIComponent(login));
    }
  });
  // Tabs: <nav data-tabs><button data-tab="x">…</button></nav> + panels [data-tab-panel="x"] in the
  // same container. Without JS every panel shows. The choice lives in the URL hash.
  function initTabs() {
    document.querySelectorAll('[data-tabs]').forEach(function (nav) {
      var root = nav.parentElement;
      var tabs = Array.prototype.slice.call(nav.querySelectorAll('[data-tab]'));
      function show(id, push) {
        if (!tabs.some(function (t) { return t.getAttribute('data-tab') === id; })) id = tabs[0].getAttribute('data-tab');
        tabs.forEach(function (t) {
          var on = t.getAttribute('data-tab') === id;
          t.setAttribute('aria-selected', on ? 'true' : 'false');
          t.classList.toggle('active', on);
        });
        root.querySelectorAll('[data-tab-panel]').forEach(function (p) {
          var shown = p.getAttribute('data-tab-panel') === id;
          p.hidden = !shown;
          if (p.hasAttribute('data-live')) {
            if (shown) startLive(p); else stopLive(p);
          }
        });
        if (push && history.replaceState) history.replaceState(null, '', '#' + id);
      }
      nav.addEventListener('click', function (e) {
        var t = e.target.closest('[data-tab]');
        if (t) show(t.getAttribute('data-tab'), true);
      });
      window.addEventListener('hashchange', function () { show(location.hash.slice(1), false); });
      show(location.hash.slice(1), false);
    });
  }
  // The "New subscription" dialog keeps a draft (name, CLI, description, credential option; never a
  // secret) in localStorage, so the login terminal opened in another tab can send the user back to the
  // half-filled dialog: /subscriptions?resume=1.
  function initSubscriptionDraft() {
    var dlg = document.getElementById('sub-new');
    var form = dlg && dlg.querySelector('form');
    if (!form) return;
    var KEY = 'fleet.subscriptionDraft';
    function field(n) { return form.elements[n]; }
    function save() {
      var cli = field('harness') && field('harness').value;
      var m = cli && form.querySelector('input[name=method_' + cli + ']:checked');
      try {
        localStorage.setItem(KEY, JSON.stringify({
          name: field('name').value, harness: cli,
          description: field('description') ? field('description').value : '', method: m ? m.value : ''
        }));
      } catch (e) {}
    }
    function clear() { try { localStorage.removeItem(KEY); } catch (e) {} }
    form.addEventListener('input', save);
    form.addEventListener('change', save);
    form.addEventListener('submit', clear);
    // opening the login terminal keeps the dialog's state even when nothing was typed yet
    form.querySelectorAll('[data-login-link]').forEach(function (a) { a.addEventListener('click', save); });
    dlg.querySelectorAll('[data-close-dialog]').forEach(function (b) { b.addEventListener('click', clear); });
    if (!/[?&]resume=1/.test(location.search) || dlg.hasAttribute('data-open-on-load')) return;
    var d;
    try { d = JSON.parse(localStorage.getItem(KEY) || 'null'); } catch (e) { d = null; }
    if (!d) {
      // no draft (e.g. another browser tab): start from the login the terminal ran
      var lm = /[?&]login=([^&]+)/.exec(location.search);
      var link = lm && form.querySelector('[data-login-link="' + decodeURIComponent(lm[1]).replace(/"/g, '') + '"]');
      var opt = link && link.closest('[data-cred-option]');
      var blk = link && link.closest('[data-cred-for]');
      if (!opt || !blk) return;
      d = { name: '', description: '', harness: blk.getAttribute('data-cred-for'), method: opt.getAttribute('data-cred-option') };
    }
    field('name').value = d.name || '';
    if (field('description')) field('description').value = d.description || '';
    var sel = field('harness');
    if (sel && d.harness) { sel.value = d.harness; showCredential(sel); }
    if (d.method) {
      var r = form.querySelector('input[name=method_' + d.harness + '][value="' + d.method + '"]');
      if (r) { r.checked = true; showCredOption(r.closest('[data-cred-for]')); }
    }
    openDialog('sub-new');
    var tok = form.querySelector('[data-cred-option]:not([hidden]) input[type=password]');
    // a token handed over by the login terminal's "Copy token & go back" (this browser only, used once)
    var TKEY = 'fleet.subscriptionToken';
    var handed = null;
    try { handed = JSON.parse(localStorage.getItem(TKEY) || 'null'); localStorage.removeItem(TKEY); } catch (e) {}
    if (tok && handed && handed.token && Date.now() - (handed.at || 0) < 10 * 60 * 1000) {
      tok.value = handed.token;
      tok.dispatchEvent(new Event('input', { bubbles: true }));
    }
    if (tok) tok.focus();
  }
  function initSubscriptionForms() {
    document.querySelectorAll('select[data-harness-select]').forEach(function (s) {
      if (s.closest('dialog') && !s.closest('dialog').open) {
        // dialog not open yet: initialize hidden state without needing a change event
      }
      showCredential(s);
    });
    document.querySelectorAll('[data-cred-for]').forEach(function (b) {
      var form = b.closest('form');
      var cli = b.getAttribute('data-cred-for');
      if (form && form.querySelector('input[name=method_' + cli + ']')) showCredOption(b);
    });
    document.querySelectorAll('.cred-detail').forEach(function (box) {
      var sel = box.querySelector('select[data-login-machine]');
      var a = box.querySelector('[data-login-link]');
      if (sel && a) a.setAttribute('href', '/subscriptions/login?machine=' + encodeURIComponent(sel.value) + '&login=' + encodeURIComponent(a.getAttribute('data-login-link')));
    });
  }

  document.addEventListener('submit', function (e) {
    var form = e.target.closest('form[data-confirm]');
    if (form && !window.confirm(form.getAttribute('data-confirm'))) e.preventDefault();
  });

  // a submitted form: its button spins, a second submit is ignored, the progress bar runs
  document.addEventListener('submit', function (e) {
    if (e.defaultPrevented) return;
    var form = e.target;
    if (form.dataset.submitting === '1') { e.preventDefault(); return; }
    form.dataset.submitting = '1';
    var b = e.submitter || form.querySelector('button[type=submit], button:not([type])');
    if (b) { b.classList.add('busy'); b.setAttribute('aria-busy', 'true'); }
    startProgress();
  });

  // --- agent profiles: which source wins a variable set to different values --------------------
  // Each profile checkbox carries data-vars='{"VAR": "<fingerprint>"}' (an HMAC of the value,
  // never the value itself). The subscription comes first, then the profiles in their order; the
  // first one wins (HOME-128). Overrides are shown at once as a notice; nothing is blocked.
  function checkCollisions(form) {
    var seen = {};
    var clashes = [];
    var picked = [];
    form.querySelectorAll('select[data-subscription]').forEach(function (sel) {
      var o = sel.options[sel.selectedIndex];
      if (o && o.hasAttribute('data-harness')) picked.push(o);
    });
    form.querySelectorAll('[data-subscription-fixed]').forEach(function (el) { picked.push(el); });
    form.querySelectorAll('input[data-vars]').forEach(function (box) { if (box.checked) picked.push(box); });
    picked.forEach(function (box) {
      var vars = {};
      try { vars = JSON.parse(box.getAttribute('data-vars') || '{}'); } catch (err) { vars = {}; }
      var profile = box.getAttribute('data-profile') || box.value;
      Object.keys(vars).forEach(function (name) {
        var prev = seen[name];
        if (prev && prev.fp !== vars[name]) {
          clashes.push(name + ': ' + prev.profile + ' wins over ' + profile);
        } else if (!prev) {
          seen[name] = { fp: vars[name], profile: profile };
        }
      });
    });
    var out = form.querySelector('[data-collisions]');
    if (out) {
      out.hidden = clashes.length === 0;
      out.textContent = clashes.length
        ? 'Set more than once, the first source wins: ' + clashes.join(', ') + '.'
        : '';
    }
  }

  document.addEventListener('change', function (e) {
    if (e.target.matches('input[data-vars], select[data-subscription]')) checkCollisions(e.target.form);
  });


  // --- environment variable editor --------------------------------------------------------------
  // [data-kv] wraps a textarea of KEY=value lines (the form value). It is shown as editable
  // key/value rows; the "List" / "Text" tabs switch between the rows and the textarea. The textarea is kept in sync,
  // so the form posts the same text in both modes (and works without JavaScript).
  function kvParse(text) {
    var rows = [];
    text.split('\n').forEach(function (line) {
      if (!line.trim() || /^\s*#/.test(line)) return;
      var i = line.indexOf('=');
      rows.push(i < 0 ? [line.trim(), ''] : [line.slice(0, i).trim(), line.slice(i + 1).replace(/\r$/, '')]);
    });
    return rows;
  }
  function kvSync(ed) {
    var lines = [];
    ed.querySelectorAll('.kv-row').forEach(function (row) {
      var k = row.querySelector('[data-k]').value.trim();
      var v = row.querySelector('[data-v]').value;
      if (k || v) lines.push(k + '=' + v);
    });
    ed.querySelector('textarea').value = lines.join('\n');
  }
  function kvRow(ed, k, v) {
    var row = document.createElement('div');
    row.className = 'kv-row';
    var key = document.createElement('input');
    key.setAttribute('data-k', '');
    key.placeholder = 'NAME';
    key.autocomplete = 'off';
    key.spellcheck = false;
    key.setAttribute('aria-label', 'Variable name');
    key.value = k;
    var val = document.createElement('input');
    val.setAttribute('data-v', '');
    val.placeholder = 'value';
    val.autocomplete = 'off';
    val.spellcheck = false;
    val.setAttribute('aria-label', 'Value');
    val.value = v;
    var del = document.createElement('button');
    del.type = 'button';
    del.className = 'icon-button';
    del.title = 'Remove';
    del.setAttribute('aria-label', 'Remove variable');
    del.textContent = '×';
    del.addEventListener('click', function () { row.remove(); kvSync(ed); });
    row.appendChild(key); row.appendChild(val); row.appendChild(del);
    return row;
  }
  function kvTabs(ed, mode) {
    ed.querySelectorAll('[data-kv-mode]').forEach(function (b) {
      var on = b.getAttribute('data-kv-mode') === mode;
      b.classList.toggle('active', on);
      b.setAttribute('aria-selected', on ? 'true' : 'false');
    });
    ed.dataset.mode = mode;
  }
  function kvShowRows(ed) {
    var box = ed.querySelector('[data-kv-rows]');
    box.innerHTML = '';
    kvParse(ed.querySelector('textarea').value).forEach(function (kv) { box.appendChild(kvRow(ed, kv[0], kv[1])); });
    box.appendChild(kvRow(ed, '', ''));
    var add = document.createElement('button');
    add.type = 'button';
    add.className = 'secondary kv-add';
    add.textContent = '+ Add variable';
    add.addEventListener('click', function () { var r = kvRow(ed, '', ''); box.insertBefore(r, add); r.querySelector('input').focus(); });
    box.appendChild(add);
    box.hidden = false;
    ed.querySelector('.kv-text').hidden = true;
    kvTabs(ed, 'rows');
  }
  function kvShowText(ed) {
    if (ed.dataset.mode === 'rows') kvSync(ed);
    ed.querySelector('[data-kv-rows]').hidden = true;
    ed.querySelector('.kv-text').hidden = false;
    kvTabs(ed, 'text');
  }
  function kvInit(ed) {
    if (ed.dataset.mode) return;
    var tabs = ed.querySelector('[data-kv-tabs]');
    tabs.hidden = false;
    tabs.addEventListener('click', function (e) {
      var b = e.target.closest('[data-kv-mode]');
      if (!b || b.getAttribute('data-kv-mode') === ed.dataset.mode) return;
      if (b.getAttribute('data-kv-mode') === 'text') { kvShowText(ed); ed.querySelector('textarea').focus(); }
      else {
        var text = ed.querySelector('textarea').value;
        if (/^\s*#/m.test(text) && !window.confirm('Comment lines are dropped in the list view. Continue?')) return;
        kvShowRows(ed);
      }
    });
    ed.addEventListener('input', function (e) { if (e.target.matches('[data-k], [data-v]')) kvSync(ed); });
    // comments only survive in the text view
    if (/^\s*#/m.test(ed.querySelector('textarea').value)) kvShowText(ed); else kvShowRows(ed);
  }

  function init() {
    document.querySelectorAll('[data-kv]').forEach(kvInit);
    initSubscriptionForms();
    initTabs();
    initSubscriptionDraft();
    document.querySelectorAll('select[data-machine-select]').forEach(function (m) {
      // start on the machine of the preselected runtime
      var rt = m.closest('form').querySelector('select[name=runtime_id]');
      var cur = rt && rt.options[rt.selectedIndex];
      if (cur && cur.getAttribute('data-machine')) m.value = cur.getAttribute('data-machine');
      filterRuntimes(m);
    });
    document.querySelectorAll('form').forEach(function (f) {
      if (f.querySelector('select[data-subscription]')) filterSubscriptions(f);
      if (f.querySelector('input[data-vars], select[data-subscription]')) checkCollisions(f);
    });
    document.querySelectorAll('dialog[data-open-on-load]').forEach(function (d) { openDialog(d.id); });
  }
  // Env tab: "Reveal" fetches one secret value on demand and toggles it back to the mask.
  document.addEventListener('click', function (e) {
    var b = e.target.closest && e.target.closest('[data-env-reveal]');
    if (!b) return;
    var out = b.parentNode.querySelector('[data-env-value]');
    if (b.getAttribute('data-shown') === '1') {
      out.textContent = '••••••••';
      b.textContent = 'Reveal';
      b.removeAttribute('data-shown');
      return;
    }
    var body = new URLSearchParams({ csrf: b.getAttribute('data-csrf'), ws: b.getAttribute('data-ws'), name: b.getAttribute('data-name') });
    b.disabled = true;
    fetch(b.getAttribute('data-url'), { method: 'POST', credentials: 'same-origin', body: body })
      .then(function (r) { return r.ok ? r.text() : Promise.reject(new Error('HTTP ' + r.status)); })
      .then(function (t) { out.textContent = t; b.textContent = 'Hide'; b.setAttribute('data-shown', '1'); })
      .catch(function () { out.textContent = '(could not reveal)'; })
      .then(function () { b.disabled = false; });
  });
  // --- (i) popovers of card titles -------------------------------------------------------------
  // <details class="info">: one open at a time, closed by a click outside or Escape.
  function closeInfos(except) {
    document.querySelectorAll('details.info[open]').forEach(function (d) { if (d !== except) d.open = false; });
  }
  document.addEventListener('click', function (e) {
    var t = e.target instanceof Element ? e.target : null;
    closeInfos(t ? t.closest('details.info') : null);
  });
  document.addEventListener('keydown', function (e) {
    if (e.key !== 'Escape') return;
    var open = document.querySelector('details.info[open]');
    if (!open) return;
    closeInfos(null);
    var s = open.querySelector('summary');
    if (s) s.focus();
  });

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', init);
  else init();
})();
