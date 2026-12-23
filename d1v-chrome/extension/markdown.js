// A small Markdown subset for the assistant's replies, built as DOM nodes (never from
// HTML text): paragraphs, headings, lists, code, bold and links. Images are not
// loaded: an address chosen by the agent must not be fetched without a click.

import { h } from './dom.js';

const INLINE = /(`[^`\n]+`)|(\*\*[^\n]+?\*\*)|(\[[^\]\n]*\]\(https?:\/\/[^\s)]+\))|(https?:\/\/[^\s<>()"'`]*[^\s<>()"'`.,;:!?。，；：！？、」』）】])/g;

function link(url, text) {
  // The address shows on hover: the text is the agent's choice.
  return h('a', { href: url, title: url, target: '_blank', rel: 'noopener noreferrer', text });
}

function inline(text) {
  const out = [];
  let last = 0;
  for (const match of text.matchAll(INLINE)) {
    out.push(text.slice(last, match.index));
    const [whole, code, bold, named, bare] = match;
    if (code) out.push(h('code', { text: code.slice(1, -1) }));
    else if (bold) out.push(h('strong', {}, inline(bold.slice(2, -2))));
    else if (named) {
      const [, label, url] = named.match(/^\[([^\]]*)\]\((.*)\)$/);
      out.push(link(url, label || url));
    } else if (bare) out.push(link(bare, bare));
    else out.push(whole);
    last = match.index + whole.length;
  }
  out.push(text.slice(last));
  return out;
}

export function markdown(source) {
  const nodes = [];
  const lines = String(source).split('\n');
  let paragraph = [];
  let list = null;
  const flush = () => {
    if (paragraph.length) nodes.push(h('p', {}, inline(paragraph.join('\n'))));
    paragraph = [];
    list = null;
  };
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    if (/^\s*```/.test(line)) {
      flush();
      const code = [];
      for (i += 1; i < lines.length && !/^\s*```/.test(lines[i]); i += 1) code.push(lines[i]);
      nodes.push(h('pre', {}, h('code', { text: code.join('\n') })));
      continue;
    }
    const heading = line.match(/^#{1,6}\s+(.*)$/);
    const item = line.match(/^\s*(?:([-*+])|(\d+)[.)])\s+(.*)$/);
    if (heading) {
      flush();
      nodes.push(h('h3', {}, inline(heading[1])));
    } else if (item) {
      const tag = item[1] ? 'ul' : 'ol';
      if (paragraph.length || !list || list.tagName.toLowerCase() !== tag) {
        flush();
        list = h(tag, tag === 'ol' ? { start: item[2] } : {});
        nodes.push(list);
      }
      list.append(h('li', {}, inline(item[3])));
    } else if (!line.trim()) {
      flush();
    } else {
      list = null;
      paragraph.push(line);
    }
  }
  flush();
  return nodes;
}
