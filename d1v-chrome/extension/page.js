// Runs inside the page (the extension's isolated world) through
// chrome.scripting.executeScript. Chrome serializes the function, so it must not use
// anything from the surrounding module: every helper lives inside it.
//
// Element refs ("e12") map to elements through a WeakRef table kept in the isolated
// world, so the page's DOM is never modified and page scripts cannot see the table.

export function d1vPage(op, args) {
  const store = (globalThis.__d1v ||= { seq: 0, byRef: new Map(), byEl: new WeakMap() });
  const MAX_NAME = 80;
  const SKIP = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'HEAD', 'META', 'LINK', 'svg', 'SVG']);
  const INTERACTIVE = new Set([
    'link', 'button', 'checkbox', 'radio', 'textbox', 'searchbox', 'combobox', 'listbox',
    'slider', 'switch', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option',
    'spinbutton', 'file', 'treeitem', 'clickable',
  ]);
  // Roles whose name already says what is inside; their text is not repeated.
  const LEAF = new Set([
    'link', 'button', 'heading', 'textbox', 'searchbox', 'combobox', 'listbox', 'img',
    'checkbox', 'radio', 'slider', 'option', 'menuitem', 'tab', 'file', 'switch',
  ]);

  const clean = (s) => String(s || '').replace(/\s+/g, ' ').trim();
  const cut = (s, n) => (s.length > n ? s.slice(0, n - 1) + '…' : s);
  const quote = (s) => s.replace(/"/g, '\\"');

  function refFor(el) {
    let ref = store.byEl.get(el);
    if (!ref) {
      ref = 'e' + ++store.seq;
      store.byEl.set(el, ref);
      store.byRef.set(ref, new WeakRef(el));
    }
    return ref;
  }

  function lookup(ref) {
    const el = store.byRef.get(String(ref || ''))?.deref();
    return el && el.isConnected ? el : null;
  }

  function gone(ref) {
    return { error: `Element ${ref} is no longer on the page. Read the page again for fresh refs.` };
  }

  function visible(el) {
    if (el.getAttribute && el.getAttribute('aria-hidden') === 'true') return false;
    const style = getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse') {
      return false;
    }
    if (style.display === 'contents') return true;
    const rect = el.getBoundingClientRect();
    return rect.width > 0 || rect.height > 0 || el.children.length > 0;
  }

  function isPassword(el) {
    return (
      el instanceof HTMLInputElement &&
      (el.type === 'password' || /password/i.test(el.getAttribute('autocomplete') || ''))
    );
  }

  function deepActive() {
    let el = document.activeElement;
    while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
    return el;
  }

  function role(el) {
    const explicit = el.getAttribute('role');
    if (explicit) return explicit.split(/\s+/)[0];
    const tag = el.tagName.toLowerCase();
    switch (tag) {
      case 'a':
        return el.hasAttribute('href') ? 'link' : null;
      case 'button':
      case 'summary':
        return 'button';
      case 'input': {
        const type = (el.getAttribute('type') || 'text').toLowerCase();
        const map = {
          checkbox: 'checkbox', radio: 'radio', button: 'button', submit: 'button',
          reset: 'button', image: 'button', range: 'slider', search: 'searchbox',
          file: 'file', hidden: null, number: 'spinbutton',
        };
        return type in map ? map[type] : 'textbox';
      }
      case 'select':
        return el.multiple ? 'listbox' : 'combobox';
      case 'textarea':
        return 'textbox';
      case 'img':
        return 'img';
      case 'h1': case 'h2': case 'h3': case 'h4': case 'h5': case 'h6':
        return 'heading';
      case 'nav': return 'navigation';
      case 'main': return 'main';
      case 'header': return 'banner';
      case 'footer': return 'contentinfo';
      case 'aside': return 'complementary';
      case 'form': return 'form';
      case 'dialog': return 'dialog';
      case 'table': return 'table';
      case 'ul': case 'ol': return 'list';
      case 'li': return 'listitem';
      case 'iframe': return 'iframe';
      case 'video': return 'video';
      default:
        break;
    }
    if (el.isContentEditable && !(el.parentElement && el.parentElement.isContentEditable)) {
      return 'textbox';
    }
    if (el.hasAttribute('onclick') || (el.hasAttribute('tabindex') && el.tabIndex >= 0)) {
      return 'clickable';
    }
    return null;
  }

  // Roles named by their content; landmarks and containers only by an explicit label.
  const NAME_FROM_CONTENT = new Set([
    'link', 'button', 'heading', 'tab', 'option', 'menuitem', 'menuitemcheckbox',
    'menuitemradio', 'treeitem', 'cell', 'columnheader', 'rowheader', 'tooltip', 'switch',
    'checkbox', 'radio', 'clickable', 'textbox',
  ]);

  function name(el, r) {
    const aria = el.getAttribute('aria-label');
    if (aria && clean(aria)) return clean(aria);
    const by = el.getAttribute('aria-labelledby');
    if (by) {
      const text = by.split(/\s+/).map((id) => document.getElementById(id)?.innerText || '').join(' ');
      if (clean(text)) return clean(text);
    }
    if (el.labels && el.labels.length) {
      const text = [...el.labels].map((label) => label.innerText).join(' ');
      if (clean(text)) return clean(text);
    }
    const tag = el.tagName;
    if (tag === 'IMG') return clean(el.getAttribute('alt') || el.getAttribute('title'));
    if (tag === 'INPUT' && ['button', 'submit', 'reset'].includes(el.type)) return clean(el.value);
    if (el.getAttribute('placeholder')) return clean(el.getAttribute('placeholder'));
    if (el.getAttribute('title')) return clean(el.getAttribute('title'));
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || tag === 'IFRAME') return '';
    if (r !== undefined && !NAME_FROM_CONTENT.has(r)) return '';
    return clean(el.innerText || el.textContent);
  }

  function describe(el, r) {
    const label = cut(name(el, r), MAX_NAME);
    let line = `- ${r}${label ? ` "${quote(label)}"` : ''} [ref=${refFor(el)}]`;
    const extras = [];
    if (r === 'heading' && /^H[1-6]$/.test(el.tagName)) extras.push('level ' + el.tagName[1]);
    if (r === 'link') extras.push('href ' + cut(el.getAttribute('href') || '', 100));
    if (isPassword(el)) extras.push('password field');
    else if ('value' in el && ['textbox', 'searchbox', 'combobox', 'spinbutton', 'slider'].includes(r)) {
      const value = clean(el.value);
      if (value) extras.push(`value "${quote(cut(value, 60))}"`);
    }
    if (el.checked) extras.push('checked');
    if (el.disabled) extras.push('disabled');
    const expanded = el.getAttribute('aria-expanded');
    if (expanded) extras.push(expanded === 'true' ? 'expanded' : 'collapsed');
    if (el.getAttribute('aria-selected') === 'true') extras.push('selected');
    if (deepActive() === el) extras.push('focused');
    if (extras.length) line += ` (${extras.join(', ')})`;
    return line;
  }

  function snapshot({ max_chars = 30000, interactive_only = false }) {
    const limit = Math.max(1000, Math.min(100000, Number(max_chars) || 30000));
    const lines = [];
    let size = 0;
    let truncated = false;
    const push = (depth, text) => {
      if (truncated) return;
      const line = '  '.repeat(Math.min(depth, 24)) + text;
      size += line.length + 1;
      if (size > limit) {
        truncated = true;
        return;
      }
      lines.push(line);
    };
    const walk = (node, depth) => {
      for (const child of node.childNodes) {
        if (truncated) return;
        if (child.nodeType === Node.TEXT_NODE) {
          if (interactive_only) continue;
          const text = clean(child.textContent);
          if (text) push(depth, `- text "${quote(cut(text, 300))}"`);
          continue;
        }
        if (child.nodeType !== Node.ELEMENT_NODE || SKIP.has(child.tagName)) continue;
        if (!visible(child)) continue;
        const r = role(child);
        const show = r && (!interactive_only || INTERACTIVE.has(r));
        if (show) push(depth, describe(child, r));
        const next = depth + (show ? 1 : 0);
        if (child.shadowRoot) walk(child.shadowRoot, next);
        if (!(r && LEAF.has(r))) walk(child, next);
      }
    };
    const scrollMax = Math.max(0, document.documentElement.scrollHeight - innerHeight);
    lines.push(
      `Page: ${document.title}`,
      `URL: ${location.href}`,
      `Scroll: ${Math.round(scrollY)} of ${scrollMax} px; viewport ${innerWidth}x${innerHeight}`,
      '',
    );
    walk(document.body || document.documentElement, 0);
    if (truncated) {
      lines.push(`[truncated at ${limit} characters: use chrome_find, interactive_only, or scroll]`);
    }
    return { output: lines.join('\n') };
  }

  function text({ max_chars = 50000 }) {
    const limit = Math.max(1000, Math.min(200000, Number(max_chars) || 50000));
    const body = document.body ? document.body.innerText : '';
    const shown = body.length > limit
      ? body.slice(0, limit) + `\n[truncated: ${body.length} characters in total]`
      : body;
    return { output: `Page: ${document.title}\nURL: ${location.href}\n\n${shown}` };
  }

  function find({ query, limit = 20 }) {
    const needle = clean(query).toLowerCase();
    if (!needle) return { error: 'query is empty' };
    const max = Math.max(1, Math.min(50, Number(limit) || 20));
    const hits = [];
    const all = document.body ? document.body.querySelectorAll('*') : [];
    for (const el of all) {
      if (hits.length >= max) break;
      if (SKIP.has(el.tagName)) continue;
      const r = role(el);
      const own = name(el, r || null);
      const hay = own ||
        clean([...el.childNodes].filter((n) => n.nodeType === Node.TEXT_NODE).map((n) => n.textContent).join(' '));
      if (!hay || !hay.toLowerCase().includes(needle)) continue;
      if (hits.some((hit) => hit.el.contains(el))) continue;
      if (!visible(el)) continue;
      hits.push({ el, line: `[ref=${refFor(el)}] ${r || el.tagName.toLowerCase()} "${quote(cut(hay, MAX_NAME))}"` });
    }
    return {
      output: hits.length
        ? hits.map((hit) => hit.line).join('\n')
        : `No visible element contains "${query}".`,
    };
  }

  function resolve({ ref }) {
    const el = lookup(ref);
    if (!el) return gone(ref);
    el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
    const rect = el.getBoundingClientRect();
    const x = rect.left + rect.width / 2;
    const y = rect.top + rect.height / 2;
    const top = document.elementFromPoint(x, y);
    const covered = !!top && top !== el && !el.contains(top) && !top.contains(el);
    return {
      x, y,
      width: rect.width,
      height: rect.height,
      covered_by: covered ? top.tagName.toLowerCase() + (top.id ? '#' + top.id : '') : null,
      label: cut(name(el), MAX_NAME),
    };
  }

  function activeInfo() {
    const el = deepActive();
    return {
      tag: el ? el.tagName.toLowerCase() : null,
      password: !!el && isPassword(el),
      frame: !!el && (el.tagName === 'IFRAME' || el.tagName === 'FRAME'),
    };
  }

  function focus({ ref, clear }) {
    const el = ref ? lookup(ref) : deepActive();
    if (!el) return ref ? gone(ref) : { error: 'Nothing is focused; pass a ref.' };
    if (isPassword(el)) return { password: true };
    if (ref) {
      el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      el.focus();
    }
    if (clear) {
      if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {
        try { el.select(); } catch (_) { /* some input types cannot select */ }
      } else if (el.isContentEditable) {
        const range = document.createRange();
        range.selectNodeContents(el);
        const selection = getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
      }
    }
    return { focused: deepActive() === el, ...activeInfo() };
  }

  function scroll({ ref, dx = 0, dy = 0, to }) {
    const before = [scrollX, scrollY];
    if (ref) {
      const el = lookup(ref);
      if (!el) return gone(ref);
      el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
    } else if (to === 'top') {
      scrollTo({ top: 0, behavior: 'instant' });
    } else if (to === 'bottom') {
      scrollTo({ top: document.documentElement.scrollHeight, behavior: 'instant' });
    } else {
      scrollBy({ left: Number(dx) || 0, top: Number(dy) || 0, behavior: 'instant' });
    }
    let moved = scrollX !== before[0] || scrollY !== before[1];
    if (!moved && !ref) {
      // Many apps scroll an inner container instead of the window.
      let el = document.elementFromPoint(innerWidth / 2, innerHeight / 2);
      while (el && el !== document.body) {
        const style = getComputedStyle(el);
        if (/(auto|scroll)/.test(style.overflowY + style.overflowX) &&
            (el.scrollHeight > el.clientHeight || el.scrollWidth > el.clientWidth)) {
          const top = to === 'top' ? -el.scrollHeight : to === 'bottom' ? el.scrollHeight : Number(dy) || 0;
          el.scrollBy({ left: Number(dx) || 0, top, behavior: 'instant' });
          moved = true;
          break;
        }
        el = el.parentElement;
      }
    }
    const max = Math.max(0, document.documentElement.scrollHeight - innerHeight);
    return { output: `Scrolled${moved ? '' : ' (nothing moved)'}; window at ${Math.round(scrollY)} of ${max} px.` };
  }

  function wait({ selector, text: needle }) {
    if (selector) {
      try {
        if (document.querySelector(selector)) return { found: true };
      } catch (error) {
        return { error: `invalid selector: ${error.message}` };
      }
    }
    if (needle && document.body && document.body.innerText.includes(needle)) return { found: true };
    return { found: false, ready: document.readyState };
  }

  switch (op) {
    case 'snapshot': return snapshot(args || {});
    case 'text': return text(args || {});
    case 'find': return find(args || {});
    case 'resolve': return resolve(args || {});
    case 'activeInfo': return activeInfo();
    case 'focus': return focus(args || {});
    case 'scroll': return scroll(args || {});
    case 'wait': return wait(args || {});
    default: return { error: `unknown page operation ${op}` };
  }
}
