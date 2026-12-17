// ZeptoBot Chrome Extension — Bridge between ZeptoBot and Chrome tabs.
// Connects via WebSocket to ZeptoBot's local server and executes DOM commands.
//
// Security: the extension and the app share a pairing code (shown in the
// ZeptoBot window, pasted once into this extension's popup). On every
// connection both sides prove they know it with HMAC-SHA256 over fresh
// nonces; the code itself is never sent. Commands are only accepted after
// the app has proved itself, so another program listening on the port
// cannot drive this browser.

const WS_URL = "ws://127.0.0.1:3847";
const SERVER_LABEL = "zeptobot-server";
const CLIENT_LABEL = "zeptobot-client";

let ws = null;
let connected = false; // paired and ready
let status = "disconnected"; // disconnected | unpaired | handshake | connected | rejected | untrusted
let reconnectTimer = null;

// ---------------------------------------------------------------------------
// Crypto helpers (Web Crypto)
// ---------------------------------------------------------------------------

function toHex(buf) {
  return [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function randomHex(bytes) {
  const a = new Uint8Array(bytes);
  crypto.getRandomValues(a);
  return toHex(a);
}

async function hmacHex(code, message) {
  const enc = new TextEncoder();
  const key = await crypto.subtle.importKey(
    "raw",
    enc.encode(code),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"]
  );
  return toHex(await crypto.subtle.sign("HMAC", key, enc.encode(message)));
}

// Compare without stopping at the first difference.
function sameHex(a, b) {
  if (typeof a !== "string" || typeof b !== "string" || a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return diff === 0;
}

async function getPairingCode() {
  const { pairingCode } = await chrome.storage.local.get("pairingCode");
  return typeof pairingCode === "string" && /^[0-9a-f]{64}$/.test(pairingCode) ? pairingCode : null;
}

// ---------------------------------------------------------------------------
// WebSocket connection
// ---------------------------------------------------------------------------

function setStatus(next) {
  status = next;
  connected = next === "connected";
  broadcastStatus();
}

async function connect() {
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) return;

  const code = await getPairingCode();
  if (!code) {
    setStatus("unpaired");
    return; // nothing to do until the user pastes a pairing code
  }

  let socket;
  try {
    socket = new WebSocket(WS_URL);
  } catch (e) {
    scheduleReconnect();
    return;
  }
  ws = socket;

  const clientNonce = randomHex(16);
  let serverNonce = null;
  let authed = false;
  let sentAuth = false;

  socket.onopen = () => {
    setStatus("handshake");
    socket.send(JSON.stringify({ type: "hello", version: "1.1.0", nonce: clientNonce }));
  };

  socket.onmessage = async (event) => {
    let msg;
    try {
      msg = JSON.parse(event.data);
    } catch {
      return;
    }

    if (!authed) {
      if (msg.type === "challenge" && !serverNonce && typeof msg.nonce === "string" && /^[0-9a-f]{32,128}$/.test(msg.nonce)) {
        serverNonce = msg.nonce;
        const expected = await hmacHex(code, `${SERVER_LABEL}|${clientNonce}|${serverNonce}`);
        if (!sameHex(expected, msg.proof)) {
          // Whatever answered on the port does not know the pairing code.
          console.warn("[ZeptoBot] Server failed pairing check; closing");
          setStatus("untrusted");
          socket.close();
          return;
        }
        const proof = await hmacHex(code, `${CLIENT_LABEL}|${clientNonce}|${serverNonce}`);
        sentAuth = true;
        socket.send(JSON.stringify({ type: "auth", proof }));
        return;
      }
      if (msg.type === "ready" && sentAuth) {
        authed = true;
        setStatus("connected");
        console.log("[ZeptoBot] Paired and connected");
        return;
      }
      if (msg.type === "rejected") {
        setStatus("rejected");
        return;
      }
      // Anything else before pairing completes is ignored.
      return;
    }

    if (msg.type === "ping") {
      socket.send(JSON.stringify({ type: "pong" }));
      return;
    }
    const result = await handleCommand(msg);
    if (socket.readyState === WebSocket.OPEN) socket.send(JSON.stringify(result));
  };

  socket.onclose = () => {
    if (ws === socket) ws = null;
    // Keep a rejected/untrusted status visible so the popup can explain it.
    if (status !== "rejected" && status !== "untrusted") setStatus("disconnected");
    else broadcastStatus();
    scheduleReconnect();
  };

  socket.onerror = () => {
    // onclose will fire after this
  };
}

function scheduleReconnect() {
  if (reconnectTimer) return;
  // Back off when pairing failed, so a wrong code does not spin.
  const delay = status === "rejected" || status === "untrusted" ? 30000 : 3000;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connect();
  }, delay);
}

// Keep-alive: retry connection every ~5s via alarm
chrome.alarms.create("zeptobot-keepalive", { periodInMinutes: 0.08 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === "zeptobot-keepalive" && !connected && status !== "rejected" && status !== "untrusted") {
    connect();
  }
});

// Start on load
connect();

// ---------------------------------------------------------------------------
// Status broadcast to popup
// ---------------------------------------------------------------------------

function broadcastStatus() {
  chrome.runtime.sendMessage({ type: "status", connected, status }).catch(() => {});
}

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  // Only this extension's own pages (the popup) may talk to the worker.
  if (sender.id !== chrome.runtime.id) return;
  if (msg.type === "get_status") {
    sendResponse({ connected, status });
  } else if (msg.type === "pairing_updated") {
    if (ws) ws.close();
    ws = null;
    status = "disconnected";
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
    connect();
    sendResponse({ ok: true });
  }
});

// ---------------------------------------------------------------------------
// Command handler
// ---------------------------------------------------------------------------

async function handleCommand(cmd) {
  const { id, action, tabId, params = {} } = cmd;
  try {
    // Resolve target tab
    let tab;
    if (tabId) {
      tab = await chrome.tabs.get(tabId);
    } else {
      const [activeTab] = await chrome.tabs.query({
        active: true,
        currentWindow: true,
      });
      tab = activeTab;
    }

    switch (action) {
      case "get_tabs":
        return await handleGetTabs(id);
      case "navigate":
        return await handleNavigate(id, tab, params);
      case "click":
        return await handleClick(id, tab, params);
      case "type":
        return await handleType(id, tab, params);
      case "read":
        return await handleRead(id, tab, params);
      case "list_elements":
        return await handleListElements(id, tab, params);
      case "execute_js":
        return await handleExecuteJs(id, tab, params);
      case "wait_for":
        return await handleWaitFor(id, tab, params);
      default:
        return { id, success: false, error: `Unknown action: ${action}` };
    }
  } catch (e) {
    return { id, success: false, error: e.message || String(e) };
  }
}

// ---------------------------------------------------------------------------
// Action handlers
// ---------------------------------------------------------------------------

async function handleGetTabs(id) {
  const tabs = await chrome.tabs.query({});
  const list = tabs.map((t) => ({
    id: t.id,
    title: t.title,
    url: t.url,
    active: t.active,
  }));
  return { id, success: true, result: JSON.stringify(list) };
}

async function handleNavigate(id, tab, params) {
  const { url } = params;
  if (!url) return { id, success: false, error: "Missing 'url' parameter" };

  await chrome.tabs.update(tab.id, { url });

  // Wait for page to finish loading (max 15s)
  await new Promise((resolve) => {
    const listener = (updatedTabId, changeInfo) => {
      if (updatedTabId === tab.id && changeInfo.status === "complete") {
        chrome.tabs.onUpdated.removeListener(listener);
        resolve();
      }
    };
    chrome.tabs.onUpdated.addListener(listener);
    setTimeout(() => {
      chrome.tabs.onUpdated.removeListener(listener);
      resolve();
    }, 15000);
  });

  const updated = await chrome.tabs.get(tab.id);
  return {
    id,
    success: true,
    result: `Navigated to ${url} — title: "${updated.title}"`,
  };
}

async function handleClick(id, tab, params) {
  const { selector, text } = params;
  if (!selector && !text)
    return { id, success: false, error: "Provide 'selector' or 'text'" };

  const results = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: (sel, txt) => {
      if (sel) {
        const el = document.querySelector(sel);
        if (el) {
          el.click();
          return "clicked: " + sel;
        }
        return "not_found: " + sel;
      }
      if (txt) {
        const lower = txt.toLowerCase();
        // Try XPath text search
        const xpath = `//*[contains(translate(text(),'ABCDEFGHIJKLMNOPQRSTUVWXYZ','abcdefghijklmnopqrstuvwxyz'), '${lower.replace(/'/g, "\\'")}')]`;
        const xr = document.evaluate(
          xpath,
          document,
          null,
          XPathResult.FIRST_ORDERED_NODE_TYPE,
          null
        );
        if (xr.singleNodeValue) {
          xr.singleNodeValue.click();
          return "clicked text: " + txt;
        }
        // Try aria-label
        const ariaEl = document.querySelector(
          `[aria-label*="${txt}" i], [data-tooltip*="${txt}" i]`
        );
        if (ariaEl) {
          ariaEl.click();
          return "clicked aria: " + txt;
        }
        // Try role=button with text
        const btns = document.querySelectorAll(
          'button, [role="button"], a, [role="link"]'
        );
        for (const b of btns) {
          if (b.textContent.toLowerCase().includes(lower)) {
            b.click();
            return "clicked button: " + txt;
          }
        }
        return "not_found: " + txt;
      }
    },
    args: [selector || null, text || null],
    world: "MAIN",
  });

  const result = results[0]?.result || "no result";
  if (result.startsWith("not_found"))
    return { id, success: false, error: result };
  return { id, success: true, result };
}

async function handleType(id, tab, params) {
  const { selector, text, value, clear_first = true } = params;
  if (!value)
    return { id, success: false, error: "Missing 'value' parameter" };

  const results = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: (sel, label, val, clear) => {
      let el = null;

      if (sel) {
        el = document.querySelector(sel);
      } else if (label) {
        // Find by label text
        for (const l of document.querySelectorAll("label")) {
          if (l.textContent.toLowerCase().includes(label.toLowerCase())) {
            el = l.htmlFor
              ? document.getElementById(l.htmlFor)
              : l.querySelector("input,textarea,select");
            if (el) break;
          }
        }
        // Try placeholder
        if (!el)
          el = document.querySelector(
            `input[placeholder*="${label}" i], textarea[placeholder*="${label}" i]`
          );
        // Try aria-label
        if (!el)
          el = document.querySelector(
            `[aria-label*="${label}" i][contenteditable], input[aria-label*="${label}" i], textarea[aria-label*="${label}" i]`
          );
      } else {
        // Use focused element
        el = document.activeElement;
      }

      if (
        !el ||
        !(
          el.tagName === "INPUT" ||
          el.tagName === "TEXTAREA" ||
          el.tagName === "SELECT" ||
          el.isContentEditable
        )
      ) {
        return "not_found: no suitable input element";
      }

      el.focus();
      if (el.isContentEditable) {
        if (clear) el.textContent = "";
        el.textContent = val;
        el.dispatchEvent(new Event("input", { bubbles: true }));
      } else {
        if (clear) el.value = "";
        el.value = val;
        el.dispatchEvent(new Event("input", { bubbles: true }));
        el.dispatchEvent(new Event("change", { bubbles: true }));
      }
      return "typed";
    },
    args: [selector || null, text || null, value, clear_first],
    world: "MAIN",
  });

  const result = results[0]?.result || "no result";
  if (result.startsWith("not_found"))
    return { id, success: false, error: result };
  return { id, success: true, result };
}

async function handleRead(id, tab, params) {
  const { selector, page_text = false } = params;

  const results = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: (sel, fullPage) => {
      if (sel) {
        const el = document.querySelector(sel);
        if (!el) return "Element not found: " + sel;
        return (el.innerText || el.textContent || el.value || "").substring(
          0,
          3000
        );
      }
      if (fullPage) {
        return (document.body.innerText || "").substring(0, 5000);
      }
      return JSON.stringify({
        title: document.title,
        url: window.location.href,
      });
    },
    args: [selector || null, page_text],
    world: "MAIN",
  });

  return { id, success: true, result: results[0]?.result || "" };
}

async function handleListElements(id, tab, params) {
  const { filter = "" } = params;

  const results = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: (filterText) => {
      const elements = [];
      const all = document.querySelectorAll(
        'a, button, input, textarea, select, [role="button"], [role="link"], [role="tab"], [onclick], [aria-label]'
      );
      for (let i = 0; i < Math.min(all.length, 100); i++) {
        const el = all[i];
        const text = (
          el.innerText ||
          el.value ||
          el.placeholder ||
          el.getAttribute("aria-label") ||
          ""
        )
          .trim()
          .substring(0, 80);
        if (
          filterText &&
          !text.toLowerCase().includes(filterText.toLowerCase())
        )
          continue;
        const tag = el.tagName.toLowerCase();
        const type = el.type || el.getAttribute("role") || "";
        const elId = el.id ? "#" + el.id : "";
        const cls =
          el.className && typeof el.className === "string"
            ? "." +
              el.className
                .split(" ")
                .filter(Boolean)
                .slice(0, 2)
                .join(".")
            : "";
        elements.push({ tag, text, type, selector: tag + elId + cls });
      }
      return JSON.stringify(elements);
    },
    args: [filter],
    world: "MAIN",
  });

  const raw = results[0]?.result || "[]";
  return { id, success: true, result: raw };
}

async function handleExecuteJs(id, tab, params) {
  const { code } = params;
  if (!code) return { id, success: false, error: "Missing 'code' parameter" };

  const results = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: (codeStr) => {
      try {
        const fn = new Function("return (" + codeStr + ")");
        const result = fn();
        if (result === undefined || result === null)
          return String(result);
        return typeof result === "object"
          ? JSON.stringify(result)
          : String(result);
      } catch (e) {
        return "Error: " + e.message;
      }
    },
    args: [code],
    world: "MAIN",
  });

  return { id, success: true, result: results[0]?.result || "undefined" };
}

async function handleWaitFor(id, tab, params) {
  const { selector, text, timeout_ms = 5000 } = params;
  if (!selector && !text)
    return { id, success: false, error: "Provide 'selector' or 'text'" };

  const results = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: (sel, txt, timeout) => {
      // Check now, then again whenever the page changes (at most every
      // 50 ms), instead of polling every 300 ms: the result comes back as soon as the
      // element or text appears.
      return new Promise((resolve) => {
        const find = () => {
          if (sel) {
            const el = document.querySelector(sel);
            if (el) return el.innerText || el.textContent || "found";
          }
          if (txt && document.body) {
            const lower = txt.toLowerCase();
            // Page text only: skip the source of scripts and styles.
            const walker = document.createTreeWalker(
              document.body,
              NodeFilter.SHOW_TEXT,
              (n) =>
                /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE)$/.test(n.parentElement?.tagName)
                  ? NodeFilter.FILTER_REJECT
                  : NodeFilter.FILTER_ACCEPT
            );
            while (walker.nextNode()) {
              if (walker.currentNode.textContent.toLowerCase().includes(lower)) {
                return walker.currentNode.parentElement.innerText.substring(0, 200);
              }
            }
          }
          return null;
        };
        let done = false;
        let scheduled = false;
        let observer;
        let timer;
        const finish = (value) => {
          if (done) return;
          done = true;
          if (observer) observer.disconnect();
          clearTimeout(timer);
          resolve(value);
        };
        const first = find();
        if (first) return finish(first);
        observer = new MutationObserver(() => {
          if (scheduled || done) return;
          scheduled = true;
          setTimeout(() => {
            scheduled = false;
            const found = find();
            if (found) finish(found);
          }, 50);
        });
        observer.observe(document.documentElement, {
          childList: true,
          subtree: true,
          characterData: true,
        });
        timer = setTimeout(() => finish(find()), timeout);
      });
    },
    args: [selector || null, text || null, timeout_ms],
    world: "MAIN",
  });

  const result = results[0]?.result;
  if (result) return { id, success: true, result };
  return {
    id,
    success: false,
    error: `Timeout: not found after ${timeout_ms}ms`,
  };
}
