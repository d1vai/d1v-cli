# Chrome Web Store submission

Upload `target/d1v-chrome-extension-<version>.zip`
(`python3 scripts/package-chrome-extension.py`) at
<https://chrome.google.com/webstore/devconsole>.

## Store listing

- **Category:** Developer Tools
- **Language:** English (the package also localises the name and description)
- **Name:** taken from the package (D1V for Chrome - AI Browser Agent).
- **Summary:** taken from the package.
- **Description:**

  > D1V for Chrome connects the D1V app on your computer to your browser. Ask about the
  > page you are on, or let the agent click, type and navigate in the tabs you share with
  > it. Pick any model your D1V app offers, paste pictures, attach files, and steer a task
  > while it runs.
  >
  > Requires the D1V app or the d1v command line, running on the same computer.
  >
  > Pages you share are read by the agent and sent to the model provider you chose.
  > "Stop agent control" cuts it off at once.

- **Screenshots:** at least one, 1280×800 or 640×400. **Icon:** `extension/icons/icon128.png`.

## Privacy practices

- **Single purpose:** Let the user's local D1V agent read and operate the browser tabs
  the user shares with it, and chat with that agent from the side panel.
- **Permission justifications:**

| Permission | Justification |
|---|---|
| `nativeMessaging` | Talks to the D1V program installed on the same computer; the extension has no server. |
| `tabs` | Lists shared tabs with their titles and addresses, and opens or switches them for a task. |
| `tabGroups` | Groups the tabs a task is using, so the user sees which they are. |
| `scripting` | Reads the text and elements of a shared page. |
| `debugger` | Sends real clicks and key presses, takes screenshots and reads console and network output of shared tabs. |
| `activeTab` | Shares the current tab when the user sends a message about it. |
| `storage` | Keeps settings, the shared tab list and the last chosen model. |
| `alarms` | Reconnects to the local program. |
| `sidePanel` | Shows the chat beside the page. |
| Host access `http://*/*`, `https://*/*` | The user can ask the agent to work on any website. It only touches tabs shared with it. |

- **Remote code:** none.
- **Data collected:** website content (of shared tabs), web history (addresses and titles
  of shared tabs), user activity (clicks and typing the agent performs). Sent to the
  program on the user's computer, which sends it to the model provider the user chose.
- Certify: not sold, not used for unrelated purposes, not used for creditworthiness.
- **Privacy policy URL:** required. Publish `privacy.md` (this folder) and give its address.
