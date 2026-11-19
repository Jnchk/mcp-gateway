// Upstream health badge for the OpenCode web UI, injected by nginx.
// Polls /gateway-status, which nginx proxies to the mcp-gateway /status endpoint
// and authenticates server-side, so no token ever reaches this file.
(() => {
  const POLL_MS = 10000;

  const el = document.createElement('div');
  el.id = 'gw-badge';
  Object.assign(el.style, {
    position: 'fixed', right: '12px', bottom: '12px', zIndex: '2147483647',
    font: '500 11px/1.7 ui-monospace, SFMono-Regular, Menlo, monospace',
    padding: '2px 9px', borderRadius: '999px', border: '1px solid',
    cursor: 'default', userSelect: 'none', whiteSpace: 'nowrap',
  });

  const isDark = () => document.documentElement.dataset.colorScheme === 'dark';
  const PALETTE = {
    ok:   { dark: ['#1f3b28', '#7ee2a8', '#2f5c41'], light: ['#e6f4ea', '#1e7a3c', '#b7dcc4'] },
    warn: { dark: ['#3b331a', '#e8c76a', '#5c5029'], light: ['#fdf3d8', '#8a6d1f', '#e8d9a8'] },
    bad:  { dark: ['#3b1f1f', '#f08a8a', '#5c2f2f'], light: ['#fde8e8', '#a33333', '#e8b8b8'] },
  };

  function show(text, title, kind) {
    const [bg, fg, border] = PALETTE[kind][isDark() ? 'dark' : 'light'];
    el.textContent = text;
    el.title = title;
    el.style.background = bg;
    el.style.color = fg;
    el.style.borderColor = border;
  }

  async function tick() {
    try {
      const res = await fetch('/gateway-status', { cache: 'no-store' });
      if (!res.ok) throw new Error(res.status);
      const { servers = [] } = await res.json();
      const down = servers.filter((s) => s.state === 'down').length;
      const rows = servers.map((s) => {
        const mark = { up: '●', idle: '○', down: '!', unknown: '?' }[s.state] || '?';
        const ms = s.latency_ms ? ` ${s.latency_ms}ms` : '';
        const err = s.last_error ? `\n    ${String(s.last_error).slice(0, 120)}` : '';
        return `${mark} ${s.name}${ms}${err}`;
      });
      const kind = down === 0 ? 'ok' : down === servers.length ? 'bad' : 'warn';
      const text = down === 0 ? 'GW ok' : `GW ${down} down`;
      show(text, rows.join('\n') || 'no upstreams', kind);
    } catch {
      show('GW ?', 'mcp-gateway status unreachable', 'bad');
    }
  }

  function mount() {
    if (!document.body || document.getElementById('gw-badge')) return;
    document.body.appendChild(el);
    el.addEventListener('click', tick);
    tick();
    setInterval(tick, POLL_MS);
  }

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', mount);
  else mount();
})();
