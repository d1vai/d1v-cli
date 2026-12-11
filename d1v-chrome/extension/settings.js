// User settings, shared by the service worker and the extension pages.

export const DEFAULTS = Object.freeze({
  /** "system" or a shipped language code (see i18n.js). */
  language: 'system',
  /** chrome_screenshot encoding: jpeg | webp | png. */
  screenshotFormat: 'jpeg',
  /** 1-100, for jpeg and webp. */
  screenshotQuality: 80,
  /** Tabs that a shared tab opens (links, window.open) join the "D1V" group. */
  autoGroup: true,
  /** Tool calls kept in the activity list. */
  activityLimit: 50,
});

export const FORMATS = ['jpeg', 'webp', 'png'];

export function normalize(raw) {
  const value = { ...DEFAULTS, ...(raw && typeof raw === 'object' ? raw : {}) };
  if (!FORMATS.includes(value.screenshotFormat)) value.screenshotFormat = DEFAULTS.screenshotFormat;
  value.screenshotQuality = clamp(value.screenshotQuality, 10, 100, DEFAULTS.screenshotQuality);
  value.activityLimit = clamp(value.activityLimit, 10, 500, DEFAULTS.activityLimit);
  value.autoGroup = value.autoGroup !== false;
  value.language = typeof value.language === 'string' ? value.language : 'system';
  return value;
}

function clamp(raw, min, max, fallback) {
  const n = Number(raw);
  return Number.isFinite(n) ? Math.max(min, Math.min(max, Math.round(n))) : fallback;
}

export async function load() {
  const stored = await chrome.storage.local.get('settings').catch(() => ({}));
  return normalize(stored.settings);
}

export async function save(patch) {
  const next = normalize({ ...(await load()), ...patch });
  await chrome.storage.local.set({ settings: next });
  return next;
}
