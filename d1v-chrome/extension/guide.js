// A guide reserves its tab while waiting for trusted input.
export const activeGuides = new Map();

// Serialized by chrome.scripting. Share only the isolated world's existing ref table.
export function guidePage({ id, ref, rect, caption, expected, timeout, origin }) {
  const store = (globalThis.__d1v ||= { seq: 0, byRef: new Map(), byEl: new WeakMap() });
  const target = store?.byRef.get(ref)?.deref();
  if ((!rect && !target?.isConnected) || location.origin !== origin) {
    return { error: 'Target unavailable. Read this tab again for fresh refs.' };
  }
  if (store.guide) return { error: 'A guide is already active in this tab.' };
  const hasText = () => document.body?.innerText.includes(expected);
  if (expected && hasText()) return { error: 'Expected text is already visible. Choose a new result.' };

  if (target) target.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
  const host = document.createElement('div');
  host.style.cssText = 'all:initial!important;position:fixed!important;inset:0!important;pointer-events:none!important;z-index:2147483647!important';
  const root = host.attachShadow({ mode: 'closed' });
  const ring = document.createElement('div');
  ring.style.cssText = 'position:absolute;border-radius:8px;outline:3px solid #ff962f;box-shadow:0 0 0 5px #23180e70';
  const note = document.createElement('div');
  note.style.cssText = 'position:absolute;width:max-content;max-width:min(340px,calc(100vw - 48px));overflow-wrap:anywhere;padding:10px 14px;background:#202124;color:white;font:500 15px/1.45 system-ui;border-radius:12px;box-shadow:0 3px 16px #0004';
  note.textContent = caption + '  ·  Esc';
  root.append(ring, note);
  document.documentElement.append(host);

  return new Promise((resolve) => {
    const events = new AbortController();
    const options = { capture: true, signal: events.signal };
    let clicked = false;
    let frame = 0;
    function finish(status) {
      events.abort();
      clearInterval(timer);
      clearTimeout(deadline);
      cancelAnimationFrame(frame);
      host.remove();
      delete store.guide;
      resolve({ status });
    }
    function position() {
      frame = 0;
      if (!host.isConnected) return finish('cancelled');
      const r = rect ? { left: rect[0], top: rect[1], width: rect[2], height: rect[3], bottom: rect[1] + rect[3] } : target.getBoundingClientRect();
      if ((!rect && (!target.isConnected || !target.checkVisibility({ checkVisibilityCSS: true }))) || !r.width || !r.height) {
        if (!clicked) return finish('lost');
        ring.hidden = true;
        return;
      }
      const x = Math.max(8, Math.min(innerWidth - note.offsetWidth - 8, r.left + (r.width - note.offsetWidth) / 2));
      const y = r.bottom + 16 + note.offsetHeight < innerHeight ? r.bottom + 16 : r.top - note.offsetHeight - 16;
      Object.assign(ring.style, { left: r.left - 4 + 'px', top: r.top - 4 + 'px', width: r.width + 8 + 'px', height: r.height + 8 + 'px' });
      note.style.left = x + 'px';
      note.style.top = Math.max(8, Math.min(innerHeight - note.offsetHeight - 8, y)) + 'px';
    }
    function schedule() {
      if (!frame) frame = requestAnimationFrame(position);
    }
    const deadline = setTimeout(() => finish('timeout'), timeout);
    const timer = setInterval(() => {
      if (clicked && hasText()) return finish('verified');
      schedule();
    }, 200);
    store.guide = { id, cancel: () => finish('cancelled') };
    window.addEventListener('scroll', rect ? () => finish('lost') : schedule, options);
    window.addEventListener('resize', rect ? () => finish('lost') : schedule, options);
    window.addEventListener('pagehide', store.guide.cancel, options);
    window.addEventListener('keydown', (event) => {
      if (event.isTrusted && event.key === 'Escape') finish('cancelled');
    }, options);
    window.addEventListener('click', (event) => {
      if (clicked || !event.isTrusted || (rect ? !(event.clientX >= rect[0] && event.clientX <= rect[0] + rect[2] && event.clientY >= rect[1] && event.clientY <= rect[1] + rect[3]) : !event.composedPath().includes(target))) return;
      if (!expected) return finish('clicked');
      if (hasText()) return finish('already_visible');
      clicked = true;
      setTimeout(() => {
        if (!events.signal.aborted && hasText()) finish('verified');
      });
    }, options);
    position();
  });
}
