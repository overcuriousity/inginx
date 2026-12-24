// The theme toggle, and nothing else.
//
// The pre-paint script in the <head> is what applies a stored choice before
// anything is drawn; this only has to keep the button honest. Three states are
// possible — light, dark, and "whatever the system says" — and the button
// names the destination rather than the state: a button reading "Dark" while
// the page is dark reads as a label rather than as something to press.
(function () {
  var btn = document.querySelector('[data-theme-toggle]');
  if (!btn) return;
  var label = btn.querySelector('[data-theme-label]');

  function current() {
    var set = document.documentElement.getAttribute('data-theme');
    if (set) return set;
    return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  }

  function paint() {
    label.textContent = current() === 'dark' ? 'Light' : 'Dark';
  }

  btn.addEventListener('click', function () {
    var next = current() === 'dark' ? 'light' : 'dark';
    document.documentElement.setAttribute('data-theme', next);
    try { localStorage.setItem('inginx.theme', next); } catch (e) {}
    paint();
  });
  paint();
})();

// A whole-row link, delegated. A table row cannot be wrapped in an <a>, and an
// inline `onclick` is exactly what `script-src 'self'` forbids — so the row
// carries `data-href` and one listener on the document turns a click into a
// navigation. A click that lands on a real control inside the row (a link, a
// button, a form field) is left alone, so the row's own actions still work.
(function () {
  document.addEventListener('click', function (e) {
    var row = e.target.closest('[data-href]');
    if (!row) return;
    if (e.target.closest('a, button, input, select, textarea, form')) return;
    window.location.href = row.getAttribute('data-href');
  });
})();

// Typed-name confirmation for actions that cannot be undone (manifest
// INT-02), after oc-kit's dialog.js. `data-oc-dialog-open="<id>"` opens a
// `<dialog>`; a form with `data-oc-confirm-name` enables its submit button
// only while the typed text equals that name exactly. Closing resets it.
(function () {
  document.addEventListener('click', function (e) {
    var opener = e.target.closest('[data-oc-dialog-open]');
    if (opener) {
      var dialog = document.getElementById(opener.getAttribute('data-oc-dialog-open'));
      if (dialog) dialog.showModal();
      return;
    }
    var closer = e.target.closest('[data-oc-dialog-close]');
    if (closer && closer.closest('dialog')) closer.closest('dialog').close();
  });
  document.addEventListener('input', function (e) {
    var form = e.target.closest('form[data-oc-confirm-name]');
    if (!form) return;
    var submit = form.querySelector('button[type="submit"]');
    var name = form.getAttribute('data-oc-confirm-name');
    if (submit) submit.disabled = !(name.length > 0 && e.target.value === name);
  });
  document.addEventListener('close', function (e) {
    var form = e.target.querySelector && e.target.querySelector('form[data-oc-confirm-name]');
    if (!form) return;
    form.reset();
    var submit = form.querySelector('button[type="submit"]');
    if (submit) submit.disabled = true;
  }, true);
})();

// The model picker: filter, live count, and the "All models" interlock. The
// interlock's *visual* half is a CSS `:has()` rule so the form is still honest
// with this file missing; what is here is the convenience — picking a model
// turns "All models" off, and turning it back on clears the picks, so the form
// never submits a contradiction.
//
// There is one picker on the key-creation form and one on each key's model
// access card, and the card is swapped out by htmx when it saves, so this
// binds per picker and re-binds after every swap rather than once at load.
(function () {
  function wire(picker) {
    if (picker.dataset.pickerWired) return;
    picker.dataset.pickerWired = '1';
    var form = picker.closest('form') || document;
    var all = form.querySelector('[data-all-models]');
    var filter = picker.querySelector('[data-model-filter]');
    var count = picker.querySelector('[data-model-count]');
    var clear = picker.querySelector('[data-model-clear]');
    var boxes = Array.prototype.slice.call(picker.querySelectorAll('input[name="model_ids"]'));

    function paint() {
      var n = boxes.filter(function (b) { return b.checked; }).length;
      if (count) count.textContent = n === 1 ? '1 selected' : n + ' selected';
    }

    picker.addEventListener('change', function (e) {
      if (e.target.name !== 'model_ids') return;
      if (e.target.checked && all) all.checked = false;
      paint();
    });

    if (all) {
      all.addEventListener('change', function () {
        if (!all.checked) return;
        boxes.forEach(function (b) { b.checked = false; });
        paint();
      });
    }

    if (clear) {
      clear.addEventListener('click', function () {
        boxes.forEach(function (b) { b.checked = false; });
        paint();
      });
    }

    if (filter) {
      filter.addEventListener('input', function () {
        var q = filter.value.trim().toLowerCase();
        boxes.forEach(function (b) {
          var row = b.parentElement;
          var name = (row.getAttribute('data-model-name') || '').toLowerCase();
          // A checked model stays visible: hiding it would hide a pick that is
          // still going to be submitted.
          row.hidden = q !== '' && !b.checked && name.indexOf(q) === -1;
        });
      });
    }

    paint();
  }

  function wireAll() {
    Array.prototype.forEach.call(document.querySelectorAll('[data-model-picker]'), wire);
  }

  wireAll();
  document.body.addEventListener('htmx:afterSwap', wireAll);
})();

// The live request log. htmx's own `every 2s` cannot skip hidden tabs here:
// its trigger conditions need eval, which the Content-Security-Policy forbids.
(function () {
  var toggle = document.querySelector('[data-live-toggle]');
  var error = document.querySelector('[data-live-error]');
  if (!toggle || !error) return;
  toggle.hidden = false;
  var box = toggle.querySelector('input');
  function isTable(e) { return e.target.matches && e.target.matches('[data-live]'); }

  setInterval(function () {
    var table = document.querySelector('[data-live]');
    if (!table || !window.htmx || document.hidden || !box.checked) return;
    if (table.classList.contains('htmx-request')) return;
    // Replacing the rows would drop a selection someone is about to copy.
    var sel = window.getSelection();
    if (sel && !sel.isCollapsed && table.contains(sel.anchorNode)) return;
    window.htmx.trigger(table, 'poll');
  }, 2000);

  ['htmx:sendError', 'htmx:responseError', 'htmx:timeout'].forEach(function (name) {
    document.addEventListener(name, function (e) { if (isTable(e)) error.hidden = false; });
  });
  document.addEventListener('htmx:beforeSwap', function (e) {
    if (isTable(e) && e.detail.xhr.status < 400) error.hidden = true;
  });
})();

// Parts of a page that show live state. htmx's own `every 2s` cannot be used,
// as above.
(function () {
  var open = {};

  setInterval(function () {
    if (!window.htmx || document.hidden) return;
    var sel = window.getSelection();
    Array.prototype.forEach.call(document.querySelectorAll('[data-poll]'), function (part) {
      if (part.classList.contains('htmx-request')) return;
      if (sel && !sel.isCollapsed && part.contains(sel.anchorNode)) return;
      window.htmx.trigger(part, 'poll');
    });
  }, 2000);

  // A replaced part keeps its opened details.
  document.addEventListener('toggle', function (e) {
    var name = e.target.getAttribute && e.target.getAttribute('data-keep-open');
    if (name) open[name] = e.target.open;
  }, true);
  document.body.addEventListener('htmx:afterSwap', function () {
    Array.prototype.forEach.call(document.querySelectorAll('[data-keep-open]'), function (d) {
      if (open[d.getAttribute('data-keep-open')]) d.open = true;
    });
  });
})();

// The queues. The server says when one changed, and the page fetches that part
// again. While no word comes, because a proxy holds the events back or inginx
// restarts, it asks every two seconds.
(function () {
  if (!document.querySelector('[data-queues]')) return;
  var source = null;
  var heard = -Infinity;
  var asked = 0;
  var stale = false;
  var started = new WeakMap();

  function refresh() {
    if (!window.htmx || document.hidden) return;
    stale = false;
    var sel = window.getSelection();
    Array.prototype.forEach.call(document.querySelectorAll('[data-queues]'), function (part) {
      if (part.classList.contains('htmx-request') || (sel && !sel.isCollapsed && part.contains(sel.anchorNode))) {
        stale = true;
        return;
      }
      window.htmx.trigger(part, 'poll');
    });
    asked = performance.now();
  }

  function listen() {
    if (source && source.readyState !== EventSource.CLOSED) return;
    source = new EventSource('/admin/live');
    source.addEventListener('queues', function () {
      heard = performance.now();
      refresh();
    });
  }

  function text(ms) {
    var s = Math.floor(ms / 1000);
    return s < 60 ? s + ' s' : Math.floor(s / 60) + ' min ' + (s % 60) + ' s';
  }

  function count() {
    var now = performance.now();
    Array.prototype.forEach.call(document.querySelectorAll('[data-timer]'), function (el) {
      if (!started.has(el)) started.set(el, now);
      var passed = now - started.get(el);
      var ms = Number(el.getAttribute('data-timer'));
      var down = el.hasAttribute('data-timer-down');
      if (down && passed >= ms) stale = true;
      var next = text(down ? Math.max(0, ms - passed) : ms + passed);
      if (el.textContent !== next) el.textContent = next;
    });
  }

  function follow() {
    if (document.hidden) {
      if (source) source.close();
      return;
    }
    listen();
    count();
  }

  document.addEventListener('visibilitychange', follow);
  document.body.addEventListener('htmx:afterSwap', count);
  setInterval(function () {
    if (document.hidden) return;
    count();
    var now = performance.now();
    if (now - heard > 15000 && now - asked >= 2000) {
      listen();
      refresh();
    } else if (stale) {
      refresh();
    }
  }, 250);
  follow();
})();

// Sortable tables. A `data-sortable` table's `th[data-sort-by]` become
// buttons; number columns sort by the cells' `data-sort`, and cells without
// one stay last either way. The choice survives an htmx swap of the table.
(function () {
  var chosen = {};

  function sort(table, index, dir) {
    var heads = table.tHead.rows[0].cells;
    var number = heads[index].getAttribute('data-sort-by') === 'number';
    function key(row) {
      var cell = row.cells[index];
      if (!number) return cell ? cell.textContent.trim() : null;
      var v = cell && cell.getAttribute('data-sort');
      return v === null || v === undefined ? null : Number(v);
    }
    var body = table.tBodies[0];
    Array.prototype.slice.call(body.rows)
      .map(function (row) { return { row: row, key: key(row) }; })
      .sort(function (a, b) {
        if (a.key === null || b.key === null) return (a.key === null) - (b.key === null);
        return dir * (number ? a.key - b.key : a.key.localeCompare(b.key, undefined, { numeric: true }));
      })
      .forEach(function (r) { body.appendChild(r.row); });
    Array.prototype.forEach.call(heads, function (th, i) {
      if (i === index) th.setAttribute('aria-sort', dir > 0 ? 'ascending' : 'descending');
      else th.removeAttribute('aria-sort');
    });
  }

  function wire(table) {
    if (table.dataset.sortWired) return;
    table.dataset.sortWired = '1';
    var name = table.getAttribute('data-sortable');
    Array.prototype.forEach.call(table.tHead.rows[0].cells, function (th, i) {
      if (!th.hasAttribute('data-sort-by')) return;
      var btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'sort';
      btn.textContent = th.textContent;
      th.textContent = '';
      th.appendChild(btn);
      btn.addEventListener('click', function () {
        var was = chosen[name];
        // Names from A, but the newest date and the largest count first.
        var first = th.getAttribute('data-sort-by') === 'number' ? -1 : 1;
        var dir = was && was.index === i ? -was.dir : first;
        chosen[name] = { index: i, dir: dir };
        sort(table, i, dir);
      });
    });
    if (chosen[name]) sort(table, chosen[name].index, chosen[name].dir);
  }

  function wireAll() {
    Array.prototype.forEach.call(document.querySelectorAll('table[data-sortable]'), wire);
  }
  wireAll();
  document.addEventListener('htmx:afterSwap', wireAll);
})();
