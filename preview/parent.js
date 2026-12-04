// The parent side of bridge scarab-frame/1, as Scarab's Run page runs it,
// for the preview server (examples/preview.rs). The URL's query picks the
// Rollout's state, the theme and the width: ?state=paused&theme=dark&width=phone.
(function () {
  'use strict';
  // The Mono palette's tokens from Scarab's web UI (styles.css), light and dark.
  var FONTS = {
    '--font-ui': '"Inter", system-ui, -apple-system, sans-serif',
    '--font-mono': '"JetBrains Mono", ui-monospace, SFMono-Regular, Menlo, monospace'
  };
  var TOKENS = {
    light: {
      '--carapace-black': '#f4f4f4', '--pine-deep': '#ebebeb', '--pine': '#1a1a1a',
      '--emerald-surface': '#ffffff', '--emerald-elevated': '#ffffff',
      '--emerald': '#262626', '--emerald-bright': '#000000', '--copper': '#6e6e6e',
      '--border-copper': 'rgba(0, 0, 0, 0.26)', '--soft-white': '#171717', '--display-ink': '#050505',
      '--sage': '#4f4f4f', '--muted-sage': '#808080', '--on-pine': '#f5f5f5',
      '--border': '#dedede', '--border-soft': '#ebebeb',
      '--ok': '#44795b', '--running': '#3e7588', '--run': '#a59145', '--danger': '#a45951',
      '--badge-ink': '#f7f7f7', '--warn': '#8b683c'
    },
    dark: {
      '--carapace-black': '#0f0f0f', '--pine-deep': '#1a1a1a', '--pine': '#e8e8e8',
      '--emerald-surface': '#171717', '--emerald-elevated': '#1f1f1f',
      '--emerald': '#e6e6e6', '--emerald-bright': '#ffffff', '--copper': '#9c9c9c',
      '--border-copper': 'rgba(255, 255, 255, 0.26)', '--soft-white': '#f2f2f2', '--display-ink': '#ffffff',
      '--sage': '#b3b3b3', '--muted-sage': '#7a7a7a', '--on-pine': '#111111',
      '--border': '#333333', '--border-soft': '#262626',
      '--ok': '#639a7a', '--running': '#5e96a9', '--run': '#c9b468', '--danger': '#c77970',
      '--badge-ink': '#0d0d0d', '--warn': '#ac885b'
    }
  };
  var STATES = {
    waiting: 'open', progressing: 'open', paused: 'open', 'blue-green': 'open',
    aborted: 'failed', healthy: 'passed'
  };

  var q = new URLSearchParams(location.search);
  var state = STATES[q.get('state')] ? q.get('state') : 'progressing';
  var mode = q.get('theme') === 'dark' ? 'dark' : 'light';
  var width = q.get('width') === 'phone' ? 'phone' : 'desktop';
  var tokens = Object.assign({}, TOKENS[mode], FONTS);

  Object.keys(tokens).forEach(function (k) { document.documentElement.style.setProperty(k, tokens[k]); });
  document.documentElement.style.colorScheme = mode;
  document.getElementById('stage').className = 'stage' + (width === 'phone' ? ' phone' : '');

  function control(id, values, current) {
    var sel = document.getElementById(id);
    if (values) {
      values.forEach(function (v) { var o = document.createElement('option'); o.textContent = v; sel.appendChild(o); });
    }
    sel.value = current;
    sel.addEventListener('change', function () {
      q.set(id, sel.value);
      location.search = q.toString();
    });
  }
  control('state', Object.keys(STATES), state);
  control('theme', null, mode);
  control('width', null, width);

  var frame = document.getElementById('frame');
  function context() {
    frame.contentWindow.postMessage({
      type: 'scarab:context', v: 1,
      context: {
        point: 'step_panel',
        run: { id: 'run-482', status: STATES[state] === 'open' ? 'running' : STATES[state] === 'passed' ? 'succeeded' : 'failed' },
        step: { id: 'canary', status: STATES[state] === 'open' ? 'waiting' : STATES[state], gate_state: STATES[state] },
        theme: { mode: mode, palette: 'mono', tokens: tokens },
        // The preview server reads the state from the token.
        token: 'preview-' + state,
        token_expires_at: Date.now() + 10 * 60 * 1000
      }
    }, '*');
  }
  window.addEventListener('message', function (e) {
    if (e.source !== frame.contentWindow) return;
    var m = e.data;
    if (!m || m.v !== 1) return;
    if (m.type === 'scarab:ready') context();
    if (m.type === 'scarab:resize' && typeof m.height === 'number') {
      frame.style.height = Math.max(80, Math.min(1200, Math.round(m.height))) + 'px';
    }
    if (m.type === 'scarab:open-link') console.log('open-link (the preview opens nothing):', m.url);
  });
  frame.addEventListener('load', context);
})();
