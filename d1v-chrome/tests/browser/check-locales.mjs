#!/usr/bin/env node
// Checks the extension's translations without a browser:
//   node d1v-chrome/tests/browser/check-locales.mjs
// - every shipped language (i18n.js LANGUAGES) has _locales/<lang>/messages.json;
// - each file has exactly English's keys, except plural keys ("x_one", "x_other"),
//   which must cover exactly the plural categories of that language (Intl.PluralRules);
// - every translation uses the same {placeholders} as English, has no "$" (Chrome's
//   own placeholder syntax) and is not empty;
// - every key the pages use (t('…') / plural('…')) exists, and no English key is unused;
// - match() maps browser language tags to the right shipped language.

import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { EXTENSION_DIR } from './lib.mjs';

export function checkLocales() {
  const problems = [];
  const dir = path.join(EXTENSION_DIR, '_locales');
  const read = (lang) => JSON.parse(fs.readFileSync(path.join(dir, lang, 'messages.json'), 'utf8'));
  const source = fs.readFileSync(path.join(EXTENSION_DIR, 'i18n.js'), 'utf8');
  const languages = JSON.parse(source.match(/export const LANGUAGES = (\[[^\]]*\])/)[1].replace(/'/g, '"'));
  const shipped = fs.readdirSync(dir).filter((name) => fs.statSync(path.join(dir, name)).isDirectory());
  for (const lang of shipped) if (!languages.includes(lang)) problems.push(`${lang}: folder exists but is not in LANGUAGES`);

  const english = read('en');
  const placeholders = (text) => [...text.matchAll(/\{(\w+)\}/g)].map((m) => m[1]).sort().join(',');
  const pluralBase = (key) => key.match(/^(.*)_(zero|one|two|few|many|other)$/)?.[1];
  const plainKeys = Object.keys(english).filter((key) => !pluralBase(key));
  const pluralKeys = [...new Set(Object.keys(english).map(pluralBase).filter(Boolean))];
  const placeholderOf = (key) => placeholders(english[key]?.message ?? english[`${key}_other`].message);

  for (const lang of languages) {
    let messages;
    try {
      messages = read(lang);
    } catch (error) {
      problems.push(`${lang}: ${error.message}`);
      continue;
    }
    const categories = new Intl.PluralRules(lang.replace('_', '-')).resolvedOptions().pluralCategories;
    const expected = new Set([...plainKeys, ...pluralKeys.flatMap((base) => categories.map((c) => `${base}_${c}`))]);
    for (const key of expected) if (!(key in messages)) problems.push(`${lang}: missing ${key}`);
    for (const key of Object.keys(messages)) if (!expected.has(key)) problems.push(`${lang}: extra key ${key}`);
    for (const [key, value] of Object.entries(messages)) {
      const text = value?.message;
      if (typeof text !== 'string' || !text.trim()) {
        problems.push(`${lang}: ${key} is empty`);
        continue;
      }
      if (text.includes('$')) problems.push(`${lang}: ${key} contains "$"`);
      const base = pluralBase(key) || key;
      if (expected.has(key) && placeholders(text) !== placeholderOf(base)) {
        problems.push(`${lang}: ${key} placeholders {${placeholders(text)}} differ from English {${placeholderOf(base)}}`);
      }
    }
  }

  // Keys used by the pages.
  const pages = ['panel.js', 'chat.js'].map((file) => fs.readFileSync(path.join(EXTENSION_DIR, file), 'utf8')).join('\n');
  const used = new Set([...pages.matchAll(/\bt\('([A-Za-z0-9_]+)'/g)].map((m) => m[1]));
  const usedPlural = new Set([...pages.matchAll(/\bplural\('([A-Za-z0-9_]+)'/g)].map((m) => m[1]));
  // Keys built from lists (the About page's points).
  for (const m of pages.matchAll(/'(about[A-Z]\w*)'/g)) used.add(m[1]);
  const manifest = fs.readFileSync(path.join(EXTENSION_DIR, 'manifest.json'), 'utf8');
  for (const m of manifest.matchAll(/__MSG_(\w+)__/g)) used.add(m[1]);
  for (const key of used) if (!(key in english)) problems.push(`en: pages use missing key ${key}`);
  for (const base of usedPlural) if (!pluralKeys.includes(base)) problems.push(`en: pages use missing plural ${base}`);
  for (const key of plainKeys) if (!used.has(key)) problems.push(`en: key ${key} is never used`);
  for (const base of pluralKeys) if (!usedPlural.has(base)) problems.push(`en: plural ${base} is never used`);
  return { problems, languages, keys: Object.keys(english).length };
}

export async function checkMatching() {
  const problems = [];
  globalThis.chrome = undefined;
  const i18n = await import(pathToFileURL(path.join(EXTENSION_DIR, 'i18n.js')).href);
  const cases = {
    'en-US': 'en', 'en-GB': 'en', 'zh-CN': 'zh_CN', zh: 'zh_CN', 'zh-Hans': 'zh_CN', 'zh-SG': 'zh_CN',
    'zh-TW': 'zh_TW', 'zh-HK': 'zh_TW', 'zh-Hant-HK': 'zh_TW', ja: 'ja', 'ja-JP': 'ja', 'ko-KR': 'ko',
    'es-419': 'es', 'es-ES': 'es', 'fr-CA': 'fr', 'de-AT': 'de', pt: 'pt_BR', 'pt-PT': 'pt_BR', 'pt-BR': 'pt_BR',
    'ru-RU': 'ru', 'nl-NL': null, ar: null,
  };
  for (const [tag, want] of Object.entries(cases)) {
    const got = i18n.match(tag);
    if (got !== want) problems.push(`match(${tag}) = ${got}, expected ${want}`);
  }
  return problems;
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { problems, languages, keys } = checkLocales();
  problems.push(...await checkMatching());
  if (problems.length) {
    console.error(problems.join('\n'));
    process.exit(1);
  }
  console.log(`locales ok: ${languages.length} languages, ${keys} English keys`);
}
