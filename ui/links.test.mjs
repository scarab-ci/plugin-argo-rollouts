// node --test ui/links.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

import links from './links.js';

const { DASHBOARD, hasLink, rolloutPath, dashboardPath } = links;
const view = { namespace: 'payments', name: 'payments-api' };

test('the slot the page names is the one the manifest declares', () => {
  const manifest = JSON.parse(readFileSync(new URL('../manifest.json', import.meta.url), 'utf8'));
  assert.deepEqual(Object.keys(manifest.links), [DASHBOARD]);
});

test('without a bound dashboard link there is no button', () => {
  for (const bound of [undefined, null, 'dashboard', [], ['other']]) {
    assert.equal(dashboardPath(bound, view), null, String(bound));
  }
  assert.equal(hasLink(['other', 'dashboard'], 'dashboard'), true);
  assert.equal(dashboardPath(['dashboard'], view), '/rollouts/rollout/payments/payments-api');
});

test('without a Rollout view there is no path', () => {
  for (const r of [undefined, null]) {
    assert.equal(rolloutPath(r), null);
    assert.equal(dashboardPath(['dashboard'], r), null);
  }
});

test('each segment is encoded', () => {
  assert.equal(
    rolloutPath({ namespace: 'ns&x', name: 'a b?#' }),
    '/rollouts/rollout/ns%26x/a%20b%3F%23',
  );
});

// Scarab refuses an open-link path that holds %2f, %5c, %2e, %25 or `;`
// before its query. Kubernetes names are DNS-1123 (lower-case letters,
// digits, `-` and `.`), which encodeURIComponent leaves as they are, so a
// path built from them holds none of those.
test('DNS-1123 names pass through unencoded, with nothing Scarab refuses', () => {
  for (const name of ['payments-api', 'a', 'web.prod-2', '0-x.y-z']) {
    for (const ns of ['payments', 'team-a', 'argo-rollouts']) {
      const path = rolloutPath({ namespace: ns, name: name });
      assert.equal(path, '/rollouts/rollout/' + ns + '/' + name);
      assert.doesNotMatch(path, /%|;/, path);
    }
  }
});

test('an empty, `.` or `..` segment gives no path', () => {
  for (const bad of [undefined, null, 1, '', '.', '..']) {
    assert.equal(rolloutPath({ namespace: bad, name: 'payments-api' }), null, String(bad));
    assert.equal(rolloutPath({ namespace: 'payments', name: bad }), null, String(bad));
    assert.equal(dashboardPath(['dashboard'], { namespace: 'payments', name: bad }), null);
  }
  assert.equal(rolloutPath({ namespace: 'payments', name: '...' }), '/rollouts/rollout/payments/...');
});
