// Terminal page: xterm.js <-> WebSocket (binary = bytes, text = resize message).
(function () {
  const el = document.getElementById("terminal");
  if (!el) return;
  const term = new Terminal({ cursorBlink: true, scrollback: 5000, fontSize: 14 });
  const fit = new FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(el);
  fit.fit();
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(`${proto}//${location.host}${el.dataset.ws}&cols=${term.cols}&rows=${term.rows}`);
  ws.binaryType = "arraybuffer";
  const enc = new TextEncoder();
  // Claude's `setup-token` prints the token wrapped over several terminal rows: join wrapped rows and
  // look for it in the screen buffer. It never leaves this page.
  let token = "";
  const scan = () => {
    const buf = term.buffer.active;
    let line = "";
    for (let i = 0; i < buf.length; i++) {
      const l = buf.getLine(i);
      if (!l) continue;
      if (!l.isWrapped && line) { const m = line.match(/sk-ant-oat01-[A-Za-z0-9_-]{20,}/); if (m) token = m[0]; line = ""; }
      line += l.translateToString(true);
    }
    const m = line.match(/sk-ant-oat01-[A-Za-z0-9_-]{20,}/);
    if (m) token = m[0];
    const box = document.getElementById("token-actions");
    if (box && token) box.hidden = false;
  };
  let scanTimer = 0;
  ws.onmessage = (e) => {
    term.write(typeof e.data === "string" ? e.data : new Uint8Array(e.data), () => {
      clearTimeout(scanTimer);
      scanTimer = setTimeout(scan, 250);
    });
  };
  const copyToken = async () => {
    try { await navigator.clipboard.writeText(token); }
    catch (_) {
      const t = document.createElement("textarea");
      t.value = token; document.body.appendChild(t); t.select(); document.execCommand("copy"); t.remove();
    }
  };
  const copyBtn = document.getElementById("copy-token");
  if (copyBtn) copyBtn.addEventListener("click", async () => {
    await copyToken();
    copyBtn.textContent = "Copied ✓";
    setTimeout(() => (copyBtn.textContent = "Copy token"), 2500);
  });
  // copy, hand the token to the subscription dialog (this browser's storage only, picked up once and
  // within 10 minutes; never sent to the portal) and go back to it
  const copyBack = document.getElementById("copy-token-back");
  if (copyBack) copyBack.addEventListener("click", async () => {
    await copyToken();
    try { localStorage.setItem("fleet.subscriptionToken", JSON.stringify({ token, at: Date.now() })); } catch (_) {}
    location.href = copyBack.dataset.href;
  });
  ws.onclose = (e) => {
    term.write(`\r\n\x1b[2m[closed${e.reason ? ": " + e.reason : ""}]\x1b[0m\r\n`);
    const st = document.getElementById("terminal-state");
    st.textContent = "closed";
    st.className = "badge idle";
  };
  term.onData((d) => ws.readyState === 1 && ws.send(enc.encode(d)));
  const resize = () => {
    fit.fit();
    if (ws.readyState === 1) ws.send(JSON.stringify({ type: "resize", cols: term.cols, rows: term.rows }));
  };
  window.addEventListener("resize", resize);
  term.focus();
})();
