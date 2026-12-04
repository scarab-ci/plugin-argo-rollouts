// The page's "Open in Argo Rollouts": whether it shows, and the path it
// asks the Run page to open under the `dashboard` link. Kept apart from
// app.js and free of the page, so `node --test ui/links.test.mjs` runs it.
// A classic script: step.html loads it before app.js, which reads it as
// `self.rolloutsLinks`; node reads it as `module.exports`.
(function (out) {
  'use strict';

  // The manifest's link slot for the Argo Rollouts dashboard.
  var DASHBOARD = 'dashboard';

  // Is the link slot `name` among `links`, the bound slots the context
  // lists?
  function hasLink(links, name) {
    return Array.isArray(links) && links.indexOf(name) !== -1;
  }

  // One path segment, encoded; null when it is empty, `.` or `..`, which a
  // URL parser drops or walks up from. Kubernetes names are DNS-1123, so
  // encodeURIComponent leaves them as they are.
  function segment(s) {
    if (typeof s !== 'string' || s === '' || s === '.' || s === '..') return null;
    return encodeURIComponent(s);
  }

  // The Rollout's page in the Argo Rollouts dashboard, as a path under the
  // dashboard link: /rollouts/rollout/<namespace>/<name>. Null without a
  // Rollout view, or when its namespace or name is empty, `.` or `..`.
  function rolloutPath(r) {
    if (!r) return null;
    var ns = segment(r.namespace);
    var name = segment(r.name);
    if (ns === null || name === null) return null;
    return '/rollouts/rollout/' + ns + '/' + name;
  }

  // The path "Open in Argo Rollouts" opens for Rollout view `r`, given the
  // bound `links`; null means the page shows no button.
  function dashboardPath(links, r) {
    return hasLink(links, DASHBOARD) ? rolloutPath(r) : null;
  }

  out.DASHBOARD = DASHBOARD;
  out.hasLink = hasLink;
  out.rolloutPath = rolloutPath;
  out.dashboardPath = dashboardPath;
})(typeof module === 'object' && module.exports ? module.exports : (self.rolloutsLinks = {}));
