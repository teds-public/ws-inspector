# ws-inspector

Opens a dedicated Chrome or Edge window, captures every WebSocket (`ws://` and `wss://`) of the pages you open in it as plaintext, and lets you degrade the network or tamper with individual messages. It implements [../PLAN.md](../PLAN.md); WinDivert (optional step 8) is not included.

- **Capture:** Chrome DevTools Protocol, auto-attached to tabs, popups, cross-origin iframes and workers. Covers the URL, the handshake headers and every frame.
- **Bad network:** a local HTTP proxy that tunnels encrypted bytes without decrypting them. It adds per-direction delay, jitter, bandwidth limits and TCP-style loss (a retransmission-sized delay, so later bytes wait too). It can also stall or cut connections. Byte order is never changed.
- **Message faults:** a script injected before page scripts wraps `WebSocket`. It can drop, delay, duplicate or rewrite messages per rule, and rules change live.

## Run

Double-click `run.bat`, or:

```powershell
cargo run --release -p wsi-gui -- --open
```

This opens the desktop window. Click **Open browser** (or pass `--open`), then type a URL in the browser window that opens. The tool uses its own profile (`%LOCALAPPDATA%\ws-inspector\profile`), so you are not signed in to anything there. Closing the window closes that browser by PID and stops the proxy.

- **Live sockets** (left): only WebSockets open right now. A socket leaves the list when its page closes, reloads or navigates away, or when the server closes it; its messages stay under *All traffic*. If the selected socket is replaced by a new one to the same URL (reload, reconnect), the view follows the new one.
- **Traffic:** text filter and Sent/Received buttons, the message list, and the full message below (JSON formatted, binary as hex), with *Copy* and *Make rule for messages like this*. Click a row to pause following; *Jump to newest* resumes.
- **Network:** delay, jitter, bandwidth and loss sliders per direction, presets, host filter, stall and cut. Changes apply at once to open connections.
- **Message rules:** add a rule, edit it in the form below the list, and save. Ticking a rule's box turns it on or off immediately.

`run.bat demo` also starts the echo server and opens its test page. `run.bat tui` starts the terminal UI instead (`cargo run --release -p ws-inspector -- --open`), where `q` quits:

| Tab | Keys |
|---|---|
| 1 Traffic | `←/→` connection, `↑/↓` message, `/` text filter, `d` direction, `End` follow, `C` clear, `E` export JSON |
| 2 Network | `↑/↓` field, `←/→` adjust (Shift ×10), `Space` on/off, `Enter` host filter, `p` preset, `r` reset, `s` stall, `x` cut |
| 3 Rules | `a` add, `Enter` edit, `Space` on/off, `x` delete; in the form `s` saves, `Esc` cancels |

`o` opens the browser again if you closed it.

The host filter takes `host` or `host:port` (a host also matches its subdomains), comma-separated. Leave it empty to target every connection. Stall and cut apply to targeted connections even while impairment is off.

The log is kept in memory only (50 000 entries) until you export it. It can contain tokens and personal data.

## Try it locally

```powershell
cargo run --release -p wsi-echo
```

This serves the RTT test page on `http://localhost:8080/` and `https://localhost:8443/`. The HTTPS certificate is self-signed, so accept the warning once in the tool's browser. The page pings every second and shows RTT, lost, out-of-order and duplicate counts, and reconnects on its own. Query options: `interval`, `pad`, `label`, `ws`, `iframe`.

## Tests

```powershell
cargo test --workspace -- --test-threads=1
```

`tests/e2e` runs one test per verification step of the plan against a real headless Chrome or Edge. It skips when neither is installed. Run single-threaded, because several tests measure latency.

## Limits

- Only the browser the tool starts can be inspected. The DevTools port listens on 127.0.0.1, and any local process can drive that browser while it runs.
- Message rules do not apply inside Web Workers or Service Workers; capture does.
- A page can detect the `WebSocket` wrapper, and replayed downstream events have `isTrusted === false`.
- A rule's delay can reorder messages relative to undelayed ones; that is the point of an application-level delay.
