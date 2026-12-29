// Which tabs the agent may use, and the tab group that shows where it is working.
//
// Scope and display are kept apart:
//
// - Scope is a list of tab ids in chrome.storage.session: tabs the agent opened, tabs
//   the user shared from the side panel or dragged into a working group or into a
//   group titled "D1V", and (a setting) tabs a shared tab opened. Closing a tab or
//   "Stop sharing" in the side panel takes it out.
// - The working group is a signal only. While a session's turn runs, the tabs it
//   touches sit in an orange group titled "⌛ <session title>"; while the session waits
//   for the user to confirm or answer, the title starts with "✋"; when the turn ends
//   the group is dissolved and the tabs are left ungrouped, as they were. One group per
//   session and window, so parallel sessions are told apart by their titles.
// - A tab already in a group the user made is never moved: it is used where it is.
// - A group the user renamed keeps the user's name.
// - Groups left behind by a browser restart (Chrome restores groups) are dissolved
//   the next time the extension starts.

import { activeGuides } from './guide.js';

export const SHARE_GROUP_TITLE = 'D1V';
export const WORKING = '⌛';
export const WAITING = '✋';
const COLOR = 'orange';
const TITLE_MAX = 36;
const KNOWN_TITLES_MAX = 40;
const ACTIVE = new Set(['running', 'waiting']);
const SESSIONS_MAX = 50;

/** tabId → session id that brought the tab in (null: shared by the user). */
const tabs = new Map();
/** groupId → { sessionId, windowId, title, renamed } for working groups we made. */
const groups = new Map();
/** session id → { title, emoji, state }. */
const sessions = new Map();
/** tabId → { windowId, index }: where a tab was before joining a group, to put it back. */
const origins = new Map();

let loaded = null;
let saveTimer = null;

// Group edits run one at a time, so two calls never create two groups for one session.
let chain = Promise.resolve();
function serial(fn) {
  const run = chain.then(fn, fn);
  chain = run.catch(() => {});
  return run;
}

// ---------------------------------------------------------------------------
// Persistence

function save() {
  if (saveTimer) return;
  saveTimer = setTimeout(() => {
    saveTimer = null;
    chrome.storage.session.set({
      taskScope: {
        tabs: [...tabs],
        groups: [...groups],
        sessions: [...sessions],
        origins: [...origins],
      },
    }).catch(() => {});
  }, 20);
}

async function rememberTitle(title) {
  const stored = await chrome.storage.local.get('workingTitles').catch(() => ({}));
  const titles = Array.isArray(stored.workingTitles) ? stored.workingTitles.filter((t) => t !== title) : [];
  titles.push(title);
  await chrome.storage.local.set({ workingTitles: titles.slice(-KNOWN_TITLES_MAX) }).catch(() => {});
}

/** Restores the scope after a worker restart; dissolves groups a browser restart left. */
export function load() {
  if (!loaded) loaded = loadOnce();
  return loaded;
}

async function loadOnce() {
  const saved = await chrome.storage.session.get('taskScope').catch(() => ({}));
  const scope = saved.taskScope;
  if (scope) {
    for (const [id, session] of scope.tabs || []) tabs.set(Number(id), session ?? null);
    for (const [id, info] of scope.groups || []) groups.set(Number(id), info);
    for (const [id, info] of scope.sessions || []) sessions.set(id, info);
    for (const [id, info] of scope.origins || []) origins.set(Number(id), info);
    // Forget what disappeared while the worker slept.
    const live = new Set((await chrome.tabs.query({})).map((tab) => tab.id));
    for (const id of [...tabs.keys()]) if (!live.has(id)) tabs.delete(id);
    for (const id of [...groups.keys()]) {
      if (!(await chrome.tabGroups.get(id).catch(() => null))) groups.delete(id);
    }
    return;
  }
  // A new browser session: Chrome may have restored working groups from the last one.
  const stored = await chrome.storage.local.get('workingTitles').catch(() => ({}));
  const known = new Set(Array.isArray(stored.workingTitles) ? stored.workingTitles : []);
  if (!known.size) return;
  const stale = (await chrome.tabGroups.query({ color: COLOR })).filter((group) => known.has(group.title));
  for (const group of stale) await ungroupAll(group.id);
}

// ---------------------------------------------------------------------------
// Scope

async function shareGroupIds() {
  const shared = await chrome.tabGroups.query({ title: SHARE_GROUP_TITLE });
  return new Set(shared.map((group) => group.id));
}

/** Tabs the agent may use, in tab-strip order. */
export async function sharedTabs() {
  await load();
  const [all, shareGroups] = await Promise.all([chrome.tabs.query({}), shareGroupIds()]);
  const result = [];
  for (const tab of all) {
    if (tabs.has(tab.id)) {
      result.push(tab);
    } else if (groups.has(tab.groupId) || shareGroups.has(tab.groupId)) {
      // The user dragged it into a working group or a "D1V" group: shared from now on.
      tabs.set(tab.id, groups.get(tab.groupId)?.sessionId ?? null);
      save();
      result.push(tab);
    }
  }
  return result;
}

export async function isShared(tabId) {
  return (await sharedTabs()).some((tab) => tab.id === Number(tabId));
}

/** Adds a tab to the scope (the side panel's "Share this tab", or a tab the agent opened). */
export async function share(tab, sessionId = null) {
  await load();
  if (!tabs.has(tab.id)) {
    tabs.set(tab.id, sessionId);
    save();
  }
  if (sessionId && ACTIVE.has(sessions.get(sessionId)?.state)) await show(tab, sessionId);
}

/** Takes a tab out of the scope and out of any group that would share it again. */
export async function unshare(tabId) {
  await load();
  const id = Number(tabId);
  activeGuides.get(id)?.();
  tabs.delete(id);
  save();
  const tab = await chrome.tabs.get(id).catch(() => null);
  if (!tab || tab.groupId === -1) return;
  const shareGroups = await shareGroupIds();
  if (groups.has(tab.groupId) || shareGroups.has(tab.groupId)) {
    await chrome.tabs.ungroup(id).catch(() => {});
  }
}

/** The session a tab was brought in by, if any. */
export function sessionOfTab(tabId) {
  return tabs.get(Number(tabId)) ?? null;
}

// ---------------------------------------------------------------------------
// Working groups

function title(sessionId, mark) {
  const info = sessions.get(sessionId) || {};
  let name = String(info.title || '').trim() || 'D1V';
  if ([...name].length > TITLE_MAX) name = [...name].slice(0, TITLE_MAX - 1).join('') + '…';
  return `${mark} ${name}`;
}

function markFor(sessionId) {
  return sessions.get(sessionId)?.state === 'waiting' ? WAITING : WORKING;
}

function groupOf(sessionId, windowId) {
  for (const [id, info] of groups) {
    if (info.sessionId === sessionId && info.windowId === windowId) return id;
  }
  return null;
}

/**
 * A session is working in `tab`: the tab joins the session's group in its window,
 * unless it already sits in a group (ours, or one the user made).
 */
export function touch(tab, sessionId) {
  if (!sessionId) return Promise.resolve();
  return load().then(() => {
    if (!tabs.has(tab.id)) {
      tabs.set(tab.id, sessionId);
      save();
    }
    const info = sessions.get(sessionId) || {};
    // A call only arrives during a turn: the session is working even if no state came yet.
    if (!ACTIVE.has(info.state)) sessions.set(sessionId, { ...info, state: 'running' });
    return show(tab, sessionId);
  });
}

function show(tab, sessionId) {
  // Fast path: nothing to do for a tab already in this session's group. Any other group
  // may be a finished turn's, still being dissolved: look again in turn.
  if (groups.get(tab.groupId)?.sessionId === sessionId) return Promise.resolve();
  return serial(async () => {
    const fresh = await chrome.tabs.get(tab.id).catch(() => null);
    if (!fresh || fresh.groupId !== -1 || fresh.pinned) return;
    let groupId = groupOf(sessionId, fresh.windowId);
    if (groupId !== null && !(await chrome.tabGroups.get(groupId).catch(() => null))) {
      groups.delete(groupId);
      groupId = null;
    }
    if (groupId !== null) {
      // Joining moves the tab next to the group; remember where it was.
      origins.set(fresh.id, { windowId: fresh.windowId, index: fresh.index });
      save();
      await chrome.tabs.group({ groupId, tabIds: [fresh.id] });
      return;
    }
    const text = title(sessionId, markFor(sessionId));
    groupId = await chrome.tabs.group({ tabIds: [fresh.id], createProperties: { windowId: fresh.windowId } });
    groups.set(groupId, { sessionId, windowId: fresh.windowId, title: text, renamed: false });
    save();
    await chrome.tabGroups.update(groupId, { title: text, color: COLOR, collapsed: false });
    await rememberTitle(text);
  });
}

/**
 * What the bridge says about a session: running (⌛), waiting for the user (✋), or
 * anything else (the turn ended: dissolve its groups).
 */
export function setSession(sessionId, update) {
  return load().then(() => serial(async () => {
    const info = { ...(sessions.get(sessionId) || {}) };
    if (update.title) info.title = update.title;
    if (update.emoji) info.emoji = update.emoji;
    if (update.state) info.state = update.state;
    // Titles are kept after a turn ends: the bridge sends a session's title only once.
    sessions.delete(sessionId);
    sessions.set(sessionId, info);
    while (sessions.size > SESSIONS_MAX) sessions.delete(sessions.keys().next().value);
    save();
    // Only a state ends a turn; a title or emoji alone just renames.
    if (update.state && !ACTIVE.has(info.state)) {
      for (const [id, group] of [...groups]) {
        if (group.sessionId === sessionId) await dissolve(id);
      }
      return;
    }
    const mark = markFor(sessionId);
    for (const [id, group] of groups) {
      if (group.sessionId !== sessionId || group.renamed) continue;
      const text = title(sessionId, mark);
      if (text === group.title) continue;
      // The group's title now is not the one we set: the user renamed it (events can be
      // missed while the worker sleeps), so keep their name.
      const current = await chrome.tabGroups.get(id).catch(() => null);
      if (!current) {
        groups.delete(id);
        save();
        continue;
      }
      if (current.title && current.title !== group.title) {
        group.renamed = true;
        save();
        continue;
      }
      group.previous = group.title;
      group.title = text;
      save();
      await chrome.tabGroups.update(id, { title: text }).catch(() => {});
      await rememberTitle(text);
    }
  }));
}

/** Every working group (the bridge or the daemon went away, or the user stopped control). */
export function endAll() {
  return load().then(() => serial(async () => {
    for (const info of sessions.values()) info.state = 'idle';
    for (const id of [...groups.keys()]) await dissolve(id);
    save();
  }));
}

async function dissolve(groupId) {
  groups.delete(groupId);
  save();
  await ungroupAll(groupId);
}

async function ungroupAll(groupId) {
  const members = await chrome.tabs.query({ groupId }).catch(() => []);
  if (!members.length) return;
  await chrome.tabs.ungroup(members.map((tab) => tab.id)).catch(() => {});
  // Tabs that joined the group go back to where they were, in their old order.
  const back = members
    .map((tab) => ({ tab, from: origins.get(tab.id) }))
    .filter(({ tab, from }) => from && from.windowId === tab.windowId)
    .sort((a, b) => a.from.index - b.from.index);
  for (const { tab, from } of back) {
    await chrome.tabs.move(tab.id, { index: from.index }).catch(() => {});
  }
  for (const tab of members) origins.delete(tab.id);
  save();
}

/** Working groups for the side panel: [{ sessionId, title, waiting, tabIds }]. */
export async function workingGroups() {
  await load();
  const result = [];
  for (const [id, info] of groups) {
    const members = await chrome.tabs.query({ groupId: id }).catch(() => []);
    result.push({ sessionId: info.sessionId, title: info.title, waiting: markFor(info.sessionId) === WAITING, tabIds: members.map((t) => t.id) });
  }
  return result;
}

// ---------------------------------------------------------------------------
// Browser events (registered by the service worker at start)

export function onTabRemoved(tabId) {
  const known = tabs.delete(tabId);
  if (origins.delete(tabId) || known) save();
}

export function onGroupUpdated(group) {
  const info = groups.get(group.id);
  // A title we did not set: the user renamed the group, keep their name from now on.
  // Events for our own edits can arrive late (the empty title of a new group, the
  // title before our last change); only a different, non-empty title is the user's.
  if (info && !info.renamed && group.title && group.title !== info.title && group.title !== info.previous) {
    info.renamed = true;
    save();
  }
}

export function onGroupRemoved(group) {
  if (groups.delete(group.id)) save();
}
