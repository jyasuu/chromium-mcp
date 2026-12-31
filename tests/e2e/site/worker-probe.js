// Classic URL worker: tries an off-list WebSocket, a same-host relative
// fetch, and reports both. Loaded through the guard wrapper when the
// fence is up.
const out = {};
try { new WebSocket('ws://localhost:8123/ws-url-worker'); out.ws = 'constructed'; }
catch (e) { out.ws = 'err ' + e.name; }
fetch('/api/products?from=worker-rel')
  .then(r => { out.relFetch = 'ok ' + r.status; postMessage(out); })
  .catch(e => { out.relFetch = 'err'; postMessage(out); });
