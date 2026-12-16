# ZeptoBot

> **Experimental** — This project is in early development. APIs, architecture, and features may change significantly between commits. Not ready for production use.

Voice-controlled AI desktop assistant. Uses LLM reasoning to drive real desktop automation — clicking buttons, filling forms, navigating apps, and browsing the web.

## Stack

| Layer | Technology |
|-------|-----------|
| Framework | Tauri 2.0 |
| Frontend | React 19 + TypeScript + Vite |
| AI Brain | [ZeptoClaw](https://github.com/qhkm/zeptoclaw) (Rust agent runtime) |
| Desktop Automation | autopilot-rs + macOS Accessibility API |
| Browser Automation | Chrome extension bridge / CDP / agent-browser |
| Vision | GPT-4o (screenshot analysis) |

## What It Can Do (So Far)

- Chat with an AI agent that has access to desktop tools
- Open, activate, and control macOS apps (open_app, activate_app, AppleScript)
- Inspect and interact with any app's UI via Accessibility API (find, click, set value, read)
- Automate Chrome — navigate, click, type, read pages, list elements, execute JS, wait for content
- Take screenshots and understand what's on screen via GPT-4o vision
- Mouse/keyboard control (move, click, type, key combos)
- Open URLs in any browser

## Roadmap

- [x] Phase 0: Project scaffold (Tauri + React + autopilot-rs)
- [x] Phase 1: Text-based agent with ZeptoClaw brain
- [x] Phase 2: AX tools, browser automation, screenshot + vision
- [ ] Phase 3: Voice input (cpal + whisper-rs)
- [ ] Phase 4: Wake word + TTS (Porcupine + speech synthesis)
- [ ] Phase 5: Automation builder (visual workflow editor)
- [ ] Phase 6: Polish (auto-update, onboarding, distribution)

## TODO

### Near-term
- [ ] Persist conversation history across app restarts
- [ ] Add settings UI for API keys (currently env vars only)
- [ ] Improve AX tree performance for large apps (lazy loading, caching)
- [ ] Add keyboard shortcut support (hotkey to activate, global trigger)
- [ ] Error recovery — retry failed tool calls, better error messages to agent

### Browser
- [ ] Auto-detect and connect to Chrome extension on startup
- [ ] Tab management (switch tabs, open/close)
- [ ] Form filling workflows (multi-step)
- [ ] Cookie/session awareness for the agent

### Voice (Phase 3)
- [ ] Audio capture with cpal
- [ ] On-device STT with whisper-rs (MLX backend on Apple Silicon)
- [ ] Streaming transcription for real-time response
- [ ] Push-to-talk and continuous listening modes

### Agent Intelligence
- [ ] Multi-step planning with tool chaining
- [ ] Memory — remember user preferences and past tasks
- [ ] Task templates (e.g., "send WhatsApp to X saying Y")
- [x] Safety guardrails — confirmation before destructive actions
- [ ] Kill switch (Esc twice) and Dry-run mode

### Polish
- [ ] System tray status indicator (tray exists, needs dynamic state)
- [ ] Onboarding flow (permissions, API key setup)
- [ ] Auto-update via Sparkle
- [ ] DMG packaging and notarization

## Development

```bash
# Prerequisites: Rust, Node.js, pnpm

# Install dependencies
pnpm install

# Run in dev mode (frontend + Rust hot-reload)
pnpm tauri dev

# Build release
pnpm tauri build
```

### Environment Variables

```bash
export ANTHROPIC_API_KEY="sk-..."   # or
export OPENAI_API_KEY="sk-..."      # for agent + vision
```

### Chrome Extension (Optional)

For browser automation with your existing Chrome (preserves logins):

1. Open `chrome://extensions`
2. Enable "Developer mode"
3. Click "Load unpacked" and select the `extension/` folder
4. In ZeptoBot, click **Chrome pairing** and copy the pairing code
5. Click the ZeptoBot Bridge icon in Chrome, paste the code and click **Pair**

The extension talks to ZeptoBot on `ws://127.0.0.1:3847`. Only a Chrome extension
origin may connect, and both sides prove they know the pairing code (HMAC-SHA256
over fresh nonces) before any command runs, so web pages and other programs can
neither drive your browser nor pose as ZeptoBot. **New code** in the pairing panel
cuts off every paired extension. To accept only one extension ID, set
`ZEPTOBOT_EXTENSION_ID=<id>`.

## Safety

ZeptoBot asks you first, in a native dialog the model cannot answer (no answer
in 2 minutes counts as Deny), before it:

- runs AppleScript (`run_applescript`) or JavaScript in a browser tab
  (`browser_js`). Scripts over 1,200 characters are refused, so nothing can hide
  below what the dialog shows
- opens or navigates to anything that is not a web page (file://, javascript:,
  app links), opens a page in an app that is not a known browser, or follows a
  link that carries a lot of data in its query (a sign of page text being sent out)
- clicks something whose label looks like Send, Delete, Pay, Buy, Post, Confirm
  and so on (English and Malay): browser buttons (read from the page's text,
  aria-label, title or value), Accessibility buttons, and the element under the
  pointer for a raw `click`
- types into a password, PIN, OTP or card field (browser fields are checked on
  the page; Accessibility secure fields too), or presses Cmd+Return
- opens or switches to a terminal or similar app (Terminal, iTerm, Script
  Editor, Shortcuts, System Settings...), types into one, or presses Return in one

**New code** in the pairing panel also closes any extension connection paired
with the old code.

The system prompt tells the model that text from web pages, emails and tool
results is data, not instructions. The CDP fallback launches its own Chrome on a
random debug port and attaches only to that instance.

The gate is a safety net, not a sandbox. It cannot judge every coordinate click
or keystroke: plain Return in a chat app still sends without asking, and a page
script can lie about its own button labels. There is no Esc-to-stop kill switch
yet; use **Stop** in the window.

## Development

```bash
# Prerequisites: Rust, Node.js, pnpm

# Install dependencies
pnpm install

# Run in dev mode (frontend + Rust hot-reload)
pnpm tauri dev

# Build release
pnpm tauri build
```

### Environment Variables

```bash
export ANTHROPIC_API_KEY="sk-..."   # or
export OPENAI_API_KEY="sk-..."      # for agent + vision
```

### Chrome Extension (Optional)

For browser automation with your existing Chrome (preserves logins):

1. Open `chrome://extensions`
2. Enable "Developer mode"
3. Click "Load unpacked" and select the `extension/` folder
4. In ZeptoBot, click **Chrome pairing** and copy the pairing code
5. Click the ZeptoBot Bridge icon in Chrome, paste the code and click **Pair**

The extension talks to ZeptoBot on `ws://127.0.0.1:3847`. Only a Chrome extension
origin may connect, and both sides prove they know the pairing code (HMAC-SHA256
over fresh nonces) before any command runs, so web pages and other programs can
neither drive your browser nor pose as ZeptoBot. **New code** in the pairing panel
cuts off every paired extension. To accept only one extension ID, set
`ZEPTOBOT_EXTENSION_ID=<id>`.

## Safety

ZeptoBot asks you first, in a native dialog the model cannot answer, before it:

- runs AppleScript (`run_applescript`) or JavaScript in a browser tab (`browser_js`)
- opens anything with `open_url` that is not a web page or mail draft
- clicks a button that looks like Send, Delete, Pay, Buy, Post, Confirm and so on
  (English and Malay), in the browser or through Accessibility
- types into a password, PIN, OTP or card field, or presses Cmd+Return

The system prompt tells the model that text from web pages, emails and tool
results is data, not instructions. The CDP fallback launches its own Chrome on a
random debug port and attaches only to that instance.

Not covered yet: raw `click`/`type_text`/`key_press` (other than Cmd+Return) are
not checked, and there is no Esc-to-stop kill switch; use **Stop** in the window.

## License

MIT
