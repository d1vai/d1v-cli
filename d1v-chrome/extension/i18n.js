// Translations for the extension's own pages. chrome.i18n.getMessage cannot switch
// language at runtime, so the pages load _locales/<lang>/messages.json themselves and
// format with t(). The manifest still uses __MSG_extName__ / __MSG_extDescription__ so
// chrome://extensions shows a localised name.
//
// Messages use named placeholders: "Attached to {count} tabs". A message that depends
// on a number has one entry per plural category of the language (Intl.PluralRules):
// "tabCount_one", "tabCount_other" (and "_few", "_many" where the language has them),
// read with plural("tabCount", n).
//
// Text that comes from the agent or from pages (tool output, page and session titles)
// is never passed through here.

export const LANGUAGES = ['en', 'zh_CN', 'zh_TW', 'ja', 'ko', 'es', 'fr', 'de', 'pt_BR', 'ru'];
const RTL = new Set(['ar', 'he', 'fa', 'ur']);

let current = { lang: 'en', tag: 'en', messages: {}, fallback: {} };

/** The shipped language closest to a BCP 47 tag ("zh-HK" -> zh_TW, "pt" -> pt_BR). */
export function match(tag) {
  const lower = String(tag || '').toLowerCase().replace('_', '-');
  if (!lower) return null;
  const exact = LANGUAGES.find((lang) => lang.toLowerCase().replace('_', '-') === lower);
  if (exact) return exact;
  const [base, ...rest] = lower.split('-');
  if (base === 'zh') {
    return rest.some((part) => ['tw', 'hk', 'mo', 'hant'].includes(part)) ? 'zh_TW' : 'zh_CN';
  }
  if (base === 'pt') return 'pt_BR';
  return LANGUAGES.find((lang) => lang.split('_')[0] === base) || null;
}

/** "system" follows the browser's UI language, then the user's preferred languages. */
export function resolve(preference) {
  if (preference && preference !== 'system' && LANGUAGES.includes(preference)) return preference;
  const candidates = [];
  try {
    candidates.push(chrome.i18n.getUILanguage());
  } catch (_) { /* not in an extension page */ }
  candidates.push(...(globalThis.navigator?.languages || []));
  for (const tag of candidates) {
    const found = match(tag);
    if (found) return found;
  }
  return 'en';
}

async function fetchMessages(lang) {
  const response = await fetch(chrome.runtime.getURL(`_locales/${lang}/messages.json`));
  if (!response.ok) throw new Error(`no messages for ${lang}`);
  const raw = await response.json();
  return Object.fromEntries(Object.entries(raw).map(([key, value]) => [key, value.message]));
}

/** Loads a language (a shipped code or "system") and applies lang/dir to the document. */
export async function load(preference = 'system') {
  const lang = resolve(preference);
  const fallback = current.fallback && Object.keys(current.fallback).length ? current.fallback : await fetchMessages('en');
  const messages = lang === 'en' ? fallback : await fetchMessages(lang).catch(() => fallback);
  const tag = lang.replace('_', '-');
  current = { lang, tag, messages, fallback };
  if (globalThis.document) {
    document.documentElement.lang = tag;
    document.documentElement.dir = RTL.has(lang.split('_')[0]) ? 'rtl' : 'ltr';
  }
  return lang;
}

export function language() {
  return current.lang;
}

export function locale() {
  return current.tag;
}

function format(text, substitutions) {
  if (!substitutions) return text;
  return text.replace(/\{(\w+)\}/g, (whole, name) =>
    (name in substitutions ? String(substitutions[name]) : whole));
}

/** The message for `key` in the current language (English if missing there). */
export function t(key, substitutions) {
  const text = current.messages[key] ?? current.fallback[key];
  if (text === undefined) return key;
  return format(text, substitutions);
}

/** A count-dependent message: `${key}_${category}` for the current language. */
export function plural(key, count, substitutions = {}) {
  const category = new Intl.PluralRules(current.tag).select(count);
  const text = current.messages[`${key}_${category}`] ?? current.messages[`${key}_other`] ??
    current.fallback[`${key}_${new Intl.PluralRules('en').select(count)}`] ?? current.fallback[`${key}_other`];
  if (text === undefined) return key;
  return format(text, { count: number(count), ...substitutions });
}

export function number(value) {
  return new Intl.NumberFormat(current.tag).format(value);
}

export function time(ms) {
  return new Intl.DateTimeFormat(current.tag, { timeStyle: 'medium' }).format(new Date(ms));
}

/** "3 minutes ago" for recent times, the clock time otherwise. */
export function ago(ms, now = Date.now()) {
  const seconds = Math.round((ms - now) / 1000);
  const rtf = new Intl.RelativeTimeFormat(current.tag, { numeric: 'auto' });
  if (Math.abs(seconds) < 60) return rtf.format(seconds, 'second');
  if (Math.abs(seconds) < 3600) return rtf.format(Math.round(seconds / 60), 'minute');
  return time(ms);
}

/** The native name of a language ("Deutsch", "日本語"). */
export function nativeName(lang) {
  const tag = lang.replace('_', '-');
  try {
    const name = new Intl.DisplayNames([tag], { type: 'language' }).of(tag);
    return name ? name.charAt(0).toLocaleUpperCase(tag) + name.slice(1) : lang;
  } catch (_) {
    return lang;
  }
}

/** Fills every [data-i18n] element of `root` (text) and [data-i18n-title] (tooltip). */
export function translate(root = document) {
  for (const el of root.querySelectorAll('[data-i18n]')) el.textContent = t(el.dataset.i18n);
  for (const el of root.querySelectorAll('[data-i18n-title]')) el.title = t(el.dataset.i18nTitle);
  for (const el of root.querySelectorAll('[data-i18n-aria]')) el.setAttribute('aria-label', t(el.dataset.i18nAria));
}
