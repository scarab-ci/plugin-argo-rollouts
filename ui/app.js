// The Rollout page in Scarab's frame (bridge scarab-frame/1). Read-only: it
// shows the traffic split with the Rollout's own steps and its analysis
// checks, and it never changes the Rollout.
//
// - On start it sends scarab:ready to the parent. The parent answers with
//   scarab:context: the theme tokens (applied as CSS custom properties on
//   :root), the step's gate state, the token the data call needs, and
//   `links`, the names of the link slots an org admin has bound.
// - It calls api/data with that token. While the gate is open it calls
//   again every 5 s; once the gate has ended the plugin answers the
//   snapshot it kept, and the page stops calling. A call for an ended gate
//   that fails is tried again 5 s later, then 10 s, 20 s, 40 s and every
//   60 s.
// - A 401 means Scarab refused the token (it ran out, or the viewer's login
//   did): it keeps the last data, posts scarab:token-refused to the parent
//   (at most once in 10 s; a refusal inside those 10 s posts when they
//   end) and waits for the next scarab:context, which carries a new one.
//   Any other failure shows "plugin unreachable" over the last data.
// - The gate states it reads are open, passed, failed, expired and
//   cancelled; any other is shown as ended, in neutral words.
// - It reports its height (scarab:resize). When `dashboard` is among the
//   bound links it shows "Open in Argo Rollouts", which asks the parent to
//   open the Rollout's path under the address the admin set
//   ({type:'scarab:open-link', v:1, link:'dashboard', path}); it never sees
//   that address and opens nothing itself.
(function () {
  'use strict';

  var POLL_MS = 5000;
  // "Open in Argo Rollouts": whether it shows and the path it opens
  // (links.js, which step.html loads before this file).
  var linkRule = self.rolloutsLinks;
  var RETRY_MAX_MS = 60000;
  var REFUSED_GAP_MS = 10000;
  var root = document.getElementById('root');
  var view = document.getElementById('view');
  var notice = document.getElementById('notice');

  var state = {
    token: null,
    ctxGate: null,      // the gate state the last context named
    links: [],          // the bound link slots the last context named
    data: null,         // the last answer of api/data
    timer: null,
    busy: false,
    again: false,
    needToken: false,   // a 401: wait for the next context
    unreachable: false,
    lastHeight: 0,
    retryMs: 0,         // the wait before an ended gate's failed call is tried again
    refusedAt: 0,       // when scarab:token-refused was last posted
    refusedTimer: null, // a post held until REFUSED_GAP_MS has passed
    fits: [],           // [label, segment] pairs of the split bar
    themed: []          // the token names applied, so a later context can drop one
  };

  // ------------------------------------------------------------ bridge
  function send(msg) {
    msg.v = 1;
    if (window.parent && window.parent !== window) window.parent.postMessage(msg, '*');
  }

  window.addEventListener('message', function (e) {
    if (e.source !== window.parent) return;
    var m = e.data;
    if (!m || typeof m !== 'object' || m.v !== 1 || m.type !== 'scarab:context') return;
    onContext(m.context || {});
  });

  function onContext(ctx) {
    applyTheme(ctx.theme);
    var hadToken = !!state.token;
    if (typeof ctx.token === 'string' && ctx.token) state.token = ctx.token;
    var gate = ctx.step && typeof ctx.step.gate_state === 'string' ? ctx.step.gate_state : null;
    var gateChanged = gate !== null && gate !== state.ctxGate;
    state.ctxGate = gate;
    var links = Array.isArray(ctx.links) ? ctx.links.filter(function (l) { return typeof l === 'string'; }) : [];
    var linksChanged = links.join(',') !== state.links.join(',');
    state.links = links;
    if (!state.token) return;
    if (!hadToken || state.needToken || gateChanged) {
      state.needToken = false;
      load();
    } else if (linksChanged && state.data) {
      render();
    }
  }

  var TOKEN_NAME = /^--[A-Za-z0-9-]{1,64}$/;
  function applyTheme(theme) {
    if (!theme || typeof theme !== 'object') return;
    var style = document.documentElement.style;
    if (theme.mode === 'light' || theme.mode === 'dark') style.colorScheme = theme.mode;
    var tokens = theme.tokens && typeof theme.tokens === 'object' ? theme.tokens : {};
    var applied = [];
    Object.keys(tokens).forEach(function (name) {
      var value = tokens[name];
      if (!TOKEN_NAME.test(name) || typeof value !== 'string' || value.length > 300) return;
      style.setProperty(name, value);
      applied.push(name);
    });
    state.themed.forEach(function (name) {
      if (applied.indexOf(name) < 0) style.removeProperty(name);
    });
    state.themed = applied;
  }

  // The parent mints a new token on this; never more than once in 10 s. A
  // refusal inside the 10 s posts when they end, if no new token has come
  // by then.
  function tokenRefused() {
    var wait = state.refusedAt ? state.refusedAt + REFUSED_GAP_MS - Date.now() : 0;
    if (wait > 0) {
      if (!state.refusedTimer) {
        state.refusedTimer = setTimeout(function () {
          state.refusedTimer = null;
          if (state.needToken) tokenRefused();
        }, wait);
      }
      return;
    }
    state.refusedAt = Date.now();
    send({ type: 'scarab:token-refused' });
  }

  function reportHeight() {
    var h = Math.ceil(root.getBoundingClientRect().height);
    if (h > 0 && h !== state.lastHeight) {
      state.lastHeight = h;
      send({ type: 'scarab:resize', height: h });
    }
  }

  // ------------------------------------------------------------ data
  function gateOpen() {
    var g = state.data && state.data.gate ? state.data.gate.state : state.ctxGate;
    return g === 'open';
  }

  function schedule() {
    clearTimeout(state.timer);
    state.timer = null;
    if (state.needToken) return;
    if (gateOpen()) {
      state.timer = setTimeout(load, POLL_MS);
    } else if (state.unreachable) {
      // An ended gate is read once; a call that failed is tried again, each
      // wait twice the last, up to 60 s.
      state.retryMs = state.retryMs ? Math.min(state.retryMs * 2, RETRY_MAX_MS) : POLL_MS;
      state.timer = setTimeout(load, state.retryMs);
    }
  }

  function load() {
    clearTimeout(state.timer);
    state.timer = null;
    if (!state.token) return;
    if (state.busy) { state.again = true; return; }
    state.busy = true;
    fetch('api/data', {
      headers: { Authorization: 'Bearer ' + state.token },
      credentials: 'omit',
      cache: 'no-store'
    }).then(function (res) {
      if (res.status === 401) {
        // Only Scarab's own refusal (code plugin_frame_session) asks the page
        // for a new token; any other 401 is shown as an error.
        return res.json().then(function (b) { return b && b.code; }, function () { return null; }).then(function (code) {
          if (code !== 'plugin_frame_session') {
            var err = new Error('HTTP 401');
            err.status = 401;
            throw err;
          }
          state.needToken = true;
          tokenRefused();
          return null;
        });
      }
      return res.json().then(function (body) {
        if (!res.ok) {
          var err = new Error(body && typeof body.error === 'string' ? body.error : 'HTTP ' + res.status);
          err.status = res.status;
          throw err;
        }
        return body;
      }, function () {
        var err = new Error('HTTP ' + res.status);
        err.status = res.status;
        throw err;
      });
    }).then(function (body) {
      state.unreachable = false;
      state.retryMs = 0;
      if (body) state.data = body;
      render();
    }, function (err) {
      if (err && (err.status === 404 || err.status === 400)) {
        state.unreachable = false;
        state.retryMs = 0;
        state.data = null;
        renderNothing(err.status === 404 ? err.message : 'Scarab sent no usable context.');
      } else {
        state.unreachable = true;
        renderNotice();
      }
    }).then(done, done);
    // Runs however the call and the render ended, so polling never stalls.
    function done() {
      state.busy = false;
      if (state.again) { state.again = false; load(); return; }
      schedule();
    }
  }

  // ------------------------------------------------------------ helpers
  function el(tag, cls, text) {
    var n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text !== undefined && text !== null) n.textContent = String(text);
    return n;
  }
  var SVG = 'http://www.w3.org/2000/svg';
  function svg(tag, attrs) {
    var n = document.createElementNS(SVG, tag);
    Object.keys(attrs || {}).forEach(function (k) { n.setAttribute(k, String(attrs[k])); });
    return n;
  }
  function clock(ms) {
    if (typeof ms !== 'number') return '';
    var d = new Date(ms);
    return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' });
  }
  function clamp(n) { return Math.max(0, Math.min(100, Number(n) || 0)); }

  // ------------------------------------------------------------ render
  function renderNotice() {
    var d = state.data;
    var rollout = d && d.rollout;
    notice.hidden = true;
    notice.className = 'notice';
    notice.textContent = '';
    if (state.unreachable) {
      var b = el('b', null, 'Plugin unreachable.');
      notice.appendChild(b);
      notice.appendChild(document.createTextNode(
        rollout && d.taken_at ? ' Showing the Rollout as read at ' + clock(d.taken_at) + '.' : ' Nothing read yet.'));
      notice.hidden = false;
    } else if (d && d.error && d.source === 'live') {
      notice.className = 'notice bad';
      notice.appendChild(el('b', null, d.error + '.'));
      if (rollout && d.taken_at) notice.appendChild(document.createTextNode(' Showing it as read at ' + clock(d.taken_at) + '.'));
      notice.hidden = false;
    }
    reportHeight();
  }

  function renderNothing(text) {
    view.textContent = '';
    view.appendChild(el('p', 'quiet', text));
    renderNotice();
  }

  function render() {
    var d = state.data;
    view.textContent = '';
    state.fits = [];
    if (!d) return renderNothing('Loading the Rollout.');
    var r = d.rollout;
    if (!r) {
      view.appendChild(el('p', 'quiet', d.error || 'No data for this Rollout.'));
      view.appendChild(foot(d, null));
      return renderNotice();
    }
    view.appendChild(head(r));
    if (r.message && failing(r)) {
      view.appendChild(el('p', 'message bad', r.message));
    } else if (r.message && r.phase !== 'Healthy') {
      view.appendChild(el('p', 'message', r.message));
    }
    // Degraded without an abort: Argo can still recover it, and the gate
    // waits.
    if (r.template_has_image && r.phase === 'Degraded' && !failing(r) && gateOpen()) {
      view.appendChild(el('p', 'stepline', 'The gate waits while the Rollout is Degraded: Argo Rollouts can recover it. The gate fails if Argo aborts the update, and its expiry ends the wait.'));
    }
    if (!r.template_has_image) {
      view.appendChild(waitingForImage(r));
    } else if (r.strategy === 'blue_green') {
      view.appendChild(blueGreen(r));
    } else if (r.strategy === 'canary') {
      view.appendChild(stepLine(r));
      view.appendChild(dial(r));
    }
    var checks = analysis(r);
    if (checks) view.appendChild(checks);
    var revs = revisions(r);
    if (revs) view.appendChild(revs);
    view.appendChild(foot(d, r));
    renderNotice();
  }

  // What makes the gate fail: Argo aborted the update or reports the spec
  // invalid.
  function failing(r) {
    return !!(r.aborted || r.invalid_spec);
  }

  function head(r) {
    var h = el('div', 'head');
    // Before the merge reaches the Rollout, its state is the earlier
    // revision's: say so rather than show that revision's phase as this one's.
    if (!r.template_has_image) {
      h.appendChild(el('span', 'pill hold', 'Waiting'));
      h.appendChild(el('span', 'summary', r.revision
        ? 'Revision ' + r.revision + ' is ' + r.phase + '.'
        : 'The Rollout is ' + r.phase + '.'));
      return h;
    }
    var phase = r.aborted ? 'Aborted' : r.invalid_spec ? 'Invalid spec' : r.phase;
    var cls = failing(r) ? 'pill bad'
      : r.phase === 'Healthy' ? 'pill ok'
      : r.phase === 'Degraded' || r.phase === 'Paused' || r.paused ? 'pill hold' : 'pill';
    h.appendChild(el('span', cls, r.paused && !failing(r) && r.phase !== 'Degraded' ? 'Paused' : phase));
    h.appendChild(facts('summary mono', r.summary));
    if (r.revision) h.appendChild(el('span', 'quiet', 'revision\u00a0' + r.revision));
    return h;
  }

  function waitingForImage(r) {
    var box = el('div', 'stepline');
    box.appendChild(document.createTextNode('The Rollout does not carry '));
    box.appendChild(imageRefs('span', 'mono', [r.image], ''));
    box.appendChild(document.createTextNode(' yet. Its pod template has '));
    box.appendChild(imageRefs('span', 'mono', r.template_images || [], 'no images', '.'));
    return box;
  }

  // A line of facts joined by " · " (the head's summary): each fact keeps
  // to one line and carries the "·" after it, so a line breaks between
  // facts, never inside one.
  function facts(cls, text) {
    var box = el('span', cls);
    var items = String(text || '').split(' · ');
    items.forEach(function (f, i) {
      if (i) box.appendChild(document.createTextNode(' '));
      box.appendChild(el('span', 'fact', i < items.length - 1 ? f + '\u00a0·' : f));
    });
    return box;
  }

  // An image reference that wraps only after a "/" or a ":"
  // (`ghcr.io/` `acme/` `payments-api:` `9f3c2e1`), and only when it is
  // wider than the line: it moves to the next line whole when it fits there
  // (style.css .ref). Each segment stays on one line, so a name never splits
  // at its hyphen. A segment longer than LONG_SEGMENT characters may still
  // wrap anywhere, so it never runs out of its box. Every reference the page
  // shows goes through here. `after` (a "," or a ".") is part of the box, so
  // it never starts a line of its own.
  var LONG_SEGMENT = 32;
  function imageRef(ref, after) {
    var span = el('span', 'ref');
    var text = String(ref), from = 0, parts = [];
    for (var i = 0; i < text.length; i++) {
      if (text[i] === '/' || text[i] === ':') { parts.push(text.slice(from, i + 1)); from = i + 1; }
    }
    if (from < text.length || !parts.length) parts.push(text.slice(from));
    parts.forEach(function (part, n) {
      if (n) span.appendChild(document.createElement('wbr'));
      span.appendChild(el('span', part.length > LONG_SEGMENT ? 'long' : null, part));
    });
    if (after) span.appendChild(el('span', null, after));
    return span;
  }

  // `refs` as a comma-separated list of imageRef, or `empty` when there
  // are none; `end` is the punctuation after the list.
  function imageRefs(tag, cls, refs, empty, end) {
    var box = el(tag, cls);
    if (!refs.length) {
      box.textContent = empty + (end || '');
      return box;
    }
    refs.forEach(function (ref, i) {
      if (i) box.appendChild(document.createTextNode(' '));
      box.appendChild(imageRef(ref, i < refs.length - 1 ? ',' : end));
    });
    return box;
  }

  function stepText(s) {
    if (!s) return '';
    if (s.kind === 'set_weight') return 'set weight ' + s.weight + '%';
    if (s.kind === 'pause') return s.duration ? 'pause ' + s.duration : 'pause until promoted';
    if (s.kind === 'analysis') return 'analysis' + (s.templates && s.templates.length ? ' (' + s.templates.join(', ') + ')' : '');
    return s.name || 'step';
  }

  function stepLine(r) {
    var steps = r.steps || [];
    var i = typeof r.current_step_index === 'number' ? r.current_step_index : 0;
    if (!steps.length) return el('p', 'stepline', 'This Rollout has no canary steps.');
    if (i >= steps.length) return el('p', 'stepline', 'All ' + steps.length + ' steps done.');
    return words(el('p', 'stepline'), 'Step ' + (i + 1) + ' of ' + steps.length + ': ' + stepText(steps[i]) + '.');
  }

  // `text` into `box`, with each word that has a "-" (an analysis template's
  // name) kept on one line, so a name never splits at its hyphen.
  function words(box, text) {
    String(text).split(/( +)/).forEach(function (w) {
      box.appendChild(w.indexOf('-') >= 0 ? el('span', 'word', w) : document.createTextNode(w));
    });
    return box;
  }

  // The split bar: the new revision from the left, the stable one on the
  // right; ticks at the Rollout's own setWeight steps; pause and analysis
  // marks above the bar at the weight they follow.
  function dial(r) {
    var steps = r.steps || [];
    var weight = clamp(r.weight);
    var current = typeof r.current_step_index === 'number' ? r.current_step_index : 0;
    var newRev = revisionOf(r, r.current_pod_hash) || 'new';
    var oldRev = revisionOf(r, r.stable_pod_hash) || 'stable';
    var wrap = el('div', 'dial');
    var rail = el('div', 'rail');
    var track = el('div', 'track');
    track.setAttribute('role', 'img');
    track.setAttribute('aria-label', weight + '% of traffic on revision ' + newRev + ', ' + (100 - weight) + '% on revision ' + oldRev);
    // Aborted, the weight is 0: the bar shows all traffic on the stable
    // revision, as its label says.
    var segNew = el('div', 'seg new');
    segNew.style.width = weight + '%';
    var segOld = el('div', 'seg old');
    segOld.style.width = (100 - weight) + '%';
    track.appendChild(segNew);
    track.appendChild(segOld);
    var fits = [];
    if (weight >= 18) {
      var l = el('span', 'seglbl', 'rev ' + newRev + ' · ' + weight + '%');
      l.style.left = '8px';
      track.appendChild(l);
      fits.push([l, segNew]);
    }
    if (weight <= 82) {
      var rl = el('span', 'seglbl', 'rev ' + oldRev + ' · ' + (100 - weight) + '%');
      rl.style.right = '8px';
      track.appendChild(rl);
      fits.push([rl, segOld]);
    }
    rail.appendChild(track);
    // A label shows only where it fits inside its segment; the bar's
    // aria-label and the ticks still say the split. Measured again when the
    // frame's width changes and when the fonts have loaded.
    state.fits = fits;
    requestAnimationFrame(function () {
      fitLabels();
      if (document.fonts && document.fonts.ready) document.fonts.ready.then(fitLabels);
    });

    // ticks
    var weights = [];
    steps.forEach(function (s) {
      if (s.kind === 'set_weight' && weights.indexOf(clamp(s.weight)) < 0) weights.push(clamp(s.weight));
    });
    var hasLow = weights.some(function (w) { return w > 0 && w < 8; });
    if (!hasLow && weights.indexOf(0) < 0) weights.unshift(0);
    weights.forEach(function (w) {
      var t = el('div', 'tick');
      t.style.left = w + '%';
      rail.appendChild(t);
      var lbl = el('span', 'ticklbl' + (weight >= w && !r.aborted ? ' reached' : ''), w + '%');
      lbl.style.left = w + '%';
      rail.appendChild(lbl);
    });

    // marks, grouped by the weight they follow
    var groups = {};
    var reached = 0;
    steps.forEach(function (s, i) {
      if (s.kind === 'set_weight') { reached = clamp(s.weight); return; }
      if (!groups[reached]) groups[reached] = [];
      groups[reached].push({ step: s, index: i });
    });
    Object.keys(groups).forEach(function (w) {
      var items = groups[w];
      var mark = el('span', 'mark');
      var cur = items.some(function (it) { return it.index === current; });
      var done = items.every(function (it) { return it.index < current; });
      if (cur && !r.aborted) mark.className = 'mark cur';
      else if (done) mark.className = 'mark done';
      items.forEach(function (it, n) {
        if (n) mark.appendChild(document.createTextNode(' '));
        var s = it.step;
        var glyph = s.kind === 'analysis' ? '◆' : s.kind === 'pause' ? '‖' : '•';
        var words = s.kind === 'analysis' ? ' analysis' : s.kind === 'pause' ? ' ' + (s.duration || 'promote') : ' ' + (s.name || 'step');
        mark.appendChild(el('span', 'g', glyph));
        mark.appendChild(el('span', 't', words));
      });
      mark.title = items.map(function (it) { return 'step ' + (it.index + 1) + ': ' + stepText(it.step); }).join('\n');
      mark.style.left = w + '%';
      rail.appendChild(mark);
    });
    wrap.appendChild(rail);
    return wrap;
  }

  function fitLabels() {
    state.fits.forEach(function (p) {
      p[0].style.display = '';
      if (p[0].getBoundingClientRect().width + 16 > p[1].getBoundingClientRect().width) p[0].style.display = 'none';
    });
  }

  function revisionOf(r, hash) {
    if (!hash) return null;
    var found = (r.revisions || []).filter(function (v) { return v.pod_template_hash === hash; })[0];
    return found && found.revision ? found.revision : null;
  }

  function blueGreen(r) {
    var bg = r.blue_green || {};
    var box = el('div', 'bg');
    function slot(title, hash, rev, live) {
      var s = el('div', 'slot' + (live ? ' live' : ''));
      s.appendChild(el('b', null, title));
      s.appendChild(document.createTextNode(rev ? '\u00a0·\u00a0revision\u00a0' + rev : ''));
      var images = (r.revisions || []).filter(function (v) { return v.pod_template_hash === hash; })[0];
      s.appendChild(images ? imageRefs('div', 'mono', images.images || [], hash || 'none') : el('div', 'mono', hash || 'none'));
      return s;
    }
    box.appendChild(slot('Active (takes traffic)', bg.active_hash, bg.active_revision, true));
    var same = !bg.preview_hash || bg.preview_hash === bg.active_hash;
    box.appendChild(same ? el('div', 'slot quiet', 'No preview revision.')
      : slot(bg.auto_promotion ? 'Preview' : 'Preview (no automatic promotion)', bg.preview_hash, bg.preview_revision, false));
    return box;
  }

  function measuredText(v) {
    if (typeof v.number === 'number') return String(Math.round(v.number * 1000) / 1000);
    return v.value || '';
  }

  function sparkline(m) {
    var nums = (m.measurements || []).filter(function (v) { return typeof v.number === 'number'; });
    if (!nums.length) return null;
    var W = 240, H = 40, pad = 5;
    var values = nums.map(function (v) { return v.number; });
    var lo = Math.min.apply(null, values), hi = Math.max.apply(null, values);
    if (m.threshold) { lo = Math.min(lo, m.threshold.value); hi = Math.max(hi, m.threshold.value); }
    var span = hi - lo || 1;
    var n = Math.max(nums.length - 1, 1);
    function x(i) { return pad + i * ((W - pad * 2) / n); }
    function y(v) { return H - pad - ((v - lo) / span) * (H - pad * 2); }
    var s = svg('svg', { viewBox: '0 0 ' + W + ' ' + H, role: 'img', 'aria-label': m.name + ': ' + values.join(', ') });
    if (m.threshold) s.appendChild(svg('line', { 'class': 'thr', x1: 0, x2: W, y1: y(m.threshold.value), y2: y(m.threshold.value) }));
    var d = nums.map(function (v, i) { return (i ? 'L ' : 'M ') + x(i).toFixed(1) + ' ' + y(v.number).toFixed(1); }).join(' ');
    s.appendChild(svg('path', { 'class': 'ln', d: d }));
    nums.forEach(function (v, i) {
      var cls = v.phase === 'Successful' ? 'pt' : (v.phase === 'Failed' || v.phase === 'Error') ? 'pt bad' : 'pt other';
      s.appendChild(svg('circle', { 'class': cls, cx: x(i).toFixed(1), cy: y(v.number).toFixed(1), r: 2.6 }));
    });
    return s;
  }

  function phaseDot(phase) {
    if (phase === 'Successful') return 'dot ok';
    if (phase === 'Failed' || phase === 'Error') return 'dot bad';
    if (phase === 'Running' || phase === 'Pending') return 'dot busy';
    return 'dot';
  }

  function analysis(r) {
    var runs = r.analysis_runs || [];
    var metrics = [];
    runs.forEach(function (run) {
      (run.metrics || []).forEach(function (m) { metrics.push({ run: run, m: m }); });
    });
    if (!metrics.length) return null;
    var box = el('div');
    box.appendChild(el('div', 'section', 'Analysis'));
    var grid = el('div', 'checks');
    metrics.forEach(function (it) {
      var m = it.m;
      var bad = m.phase === 'Failed' || m.phase === 'Error';
      var c = el('div', 'check' + (bad ? ' bad' : ''));
      var h = el('div', 'h');
      var name = el('b');
      name.appendChild(el('span', phaseDot(m.phase)));
      name.appendChild(document.createTextNode(m.name));
      name.title = it.run.name + (it.run.kind ? ' (' + it.run.kind + ')' : '');
      h.appendChild(name);
      var last = (m.measurements || [])[m.measurements.length - 1];
      var count = m.count ? m.measured + '/' + m.count : String(m.measured);
      h.appendChild(el('span', 'v', (last ? measuredText(last) + ' · ' : '') + count));
      c.appendChild(h);
      var line = sparkline(m);
      if (line) c.appendChild(line);
      var cond = m.success_condition ? 'pass if ' + m.success_condition : m.failure_condition ? 'fail if ' + m.failure_condition : '';
      if (cond) c.appendChild(el('div', 'cond', cond));
      if (m.message && bad) c.appendChild(el('div', 'cond', m.message));
      grid.appendChild(c);
    });
    box.appendChild(grid);
    return box;
  }

  function revisions(r) {
    var revs = r.revisions || [];
    if (!revs.length) return null;
    var box = el('div');
    box.appendChild(el('div', 'section', 'Revisions'));
    var table = el('table', 'revs');
    revs.forEach(function (v) {
      var tr = el('tr');
      tr.appendChild(el('td', 'n', v.revision ? 'rev ' + v.revision : v.pod_template_hash));
      tr.appendChild(el('td', 'r', v.role));
      tr.appendChild(imageRefs('td', 'img', v.images || [], ''));
      tr.appendChild(el('td', 'p', v.ready_replicas + '/' + v.replicas));
      tr.title = 'pods ready / pods';
      table.appendChild(tr);
    });
    box.appendChild(table);
    return box;
  }

  // How the gate ended, in words for "As read …": a state this page does
  // not know reads as "before the gate ended".
  var ENDED = {
    passed: 'when the gate passed',
    failed: 'when the gate failed',
    expired: 'before the gate expired',
    cancelled: 'before the gate was cancelled'
  };
  var ENDED_SHORT = {
    passed: 'The gate passed.',
    failed: 'The gate failed.',
    expired: 'The gate expired.',
    cancelled: 'The gate was cancelled.'
  };

  function foot(d, r) {
    var f = el('div', 'foot');
    var when;
    var gate = d.gate && typeof d.gate.state === 'string' ? d.gate.state : '';
    var known = Object.prototype.hasOwnProperty.call(ENDED, gate);
    if (d.source === 'snapshot') {
      // A snapshot the plugin kept as it answered says how; one kept
      // before the gate ended some other way says only that.
      var how = d.final && known ? ENDED[gate]
        : known && gate !== 'passed' && gate !== 'failed' ? ENDED[gate]
        : 'before the gate ended';
      when = 'As read ' + how + (d.taken_at ? ', ' + clock(d.taken_at) : '') + '.';
    } else if (d.source === 'none') {
      when = known ? ENDED_SHORT[gate] : 'The gate has ended.';
    } else {
      when = d.taken_at ? 'Read at\u00a0' + clock(d.taken_at) + '.' : '';
    }
    f.appendChild(el('span', null, when));
    var path = linkRule.dashboardPath(state.links, r);
    if (path) {
      var b = el('button', 'link', 'Open in Argo Rollouts ↗');
      b.type = 'button';
      b.addEventListener('click', function () { send({ type: 'scarab:open-link', link: linkRule.DASHBOARD, path: path }); });
      f.appendChild(b);
    }
    if (r && r.weight_from_router === false && r.strategy === 'canary' && !r.aborted && r.weight > 0 && r.weight < 100) {
      f.appendChild(el('span', null, 'Without traffic routing, the split is the step’s weight, made by Pod counts.'));
    }
    return f;
  }

  // ------------------------------------------------------------ start
  function resized() {
    fitLabels();
    reportHeight();
  }
  if (typeof ResizeObserver === 'function') {
    new ResizeObserver(resized).observe(root);
  } else {
    window.addEventListener('resize', resized);
  }
  if (document.fonts && document.fonts.addEventListener) document.fonts.addEventListener('loadingdone', fitLabels);
  document.addEventListener('visibilitychange', function () {
    if (!document.hidden && gateOpen() && !state.timer && !state.busy) load();
  });
  send({ type: 'scarab:ready' });
  reportHeight();
})();
