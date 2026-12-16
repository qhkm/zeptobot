const dot = document.getElementById("dot");
const label = document.getElementById("label");
const hint = document.getElementById("hint");
const form = document.getElementById("pair");
const codeInput = document.getElementById("code");
const saveBtn = document.getElementById("save");
const errorEl = document.getElementById("error");

const STATES = {
  connected: ["on", "Connected", "ZeptoBot can control this browser."],
  handshake: ["wait", "Pairing…", "Checking the pairing code with ZeptoBot."],
  unpaired: ["off", "Not paired", "Paste the pairing code shown in the ZeptoBot window."],
  rejected: ["off", "Code does not match", "Copy the pairing code again from the ZeptoBot window and pair."],
  // The app proves itself first, so a mismatched code shows up here too.
  untrusted: ["off", "Code does not match", "Copy the pairing code again from the ZeptoBot window and pair. (If you did not change it, another program may be using port 3847; nothing was sent to it.)"],
  disconnected: ["off", "Disconnected", "Start ZeptoBot to connect."],
};

function update(res) {
  const status = (res && res.status) || (res && res.connected ? "connected" : "disconnected");
  const [cls, text, help] = STATES[status] || STATES.disconnected;
  dot.className = `dot ${cls}`;
  label.textContent = text;
  hint.textContent = help;
  saveBtn.textContent = status === "connected" ? "Pair again" : "Pair";
}

form.addEventListener("submit", async (e) => {
  e.preventDefault();
  const code = codeInput.value.trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(code)) {
    errorEl.textContent = "The code is 64 characters, 0-9 and a-f.";
    return;
  }
  errorEl.textContent = "";
  await chrome.storage.local.set({ pairingCode: code });
  codeInput.value = "";
  chrome.runtime.sendMessage({ type: "pairing_updated" });
});

chrome.runtime.sendMessage({ type: "get_status" }, (res) => update(res));

chrome.runtime.onMessage.addListener((msg) => {
  if (msg.type === "status") update(msg);
});
