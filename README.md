# ws-inspector

Opens a dedicated Chrome or Edge window, captures every WebSocket (`ws://` and `wss://`) of the pages you open in it as plaintext, and lets you degrade the network or tamper with individual messages. It implements [../PLAN.md](../PLAN.md); WinDivert (optional step 8) is not included.

- **Capture:** Chrome DevTools Protocol, auto-attached to tabs, popups, cross-origin iframes and workers. Covers the URL, the handshake headers and every frame.
- **Bad network:** a local HTTP proxy that tunnels encrypted bytes without decrypting them. It adds per-direction delay, jitter, bandwidth limits and TCP-style loss (a retransmission-sized delay, so later bytes wait too). It can also stall or cut connections. Byte order is never changed.
- **Message faults:** a script injected before page scripts wraps `WebSocket`. It can drop, delay, duplicate or rewrite messages per rule, and rules change live.

![Traffic tab capturing the echo server's test page](docs/images/traffic.png)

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

`run.bat demo` also starts the echo server and opens its test page.

| Network: the 3G preset aimed at one host | Message rules: drop 20 % of upload frames |
|---|---|
| ![Network tab](docs/images/network.png) | ![Message rules tab](docs/images/rules.png) |

## Protobuf

Binary frames can be decoded with your `.proto` files, as in Proto Inspector. Load a file or a whole folder in the **Decoders** tab, or pass `--proto <file or folder>` (repeatable). A folder keeps each file's path relative to it for imports; `google/protobuf/*` is built in; `.meta`, `.json`, `.txt` and dotfiles are skipped.

![Opcode-prefixed LoginRequest frames decoded with a .proto file](docs/images/protobuf.png)

### Several protocols on one page

A page can open several sockets that use different `.proto` files. Each **profile** in the Decoders tab has its own schemas, frame prefix and auto-decode rules, so two sockets can reuse the same opcode or message name for different types. `--proto NAME=PATH` loads into the profile called NAME and creates it if missing (`--proto PATH` loads into the selected profile).

A socket uses, in this order:

1. The profile picked for it in the message detail (**Decode with**: Auto, a profile, or Nothing). It lasts until the socket closes.
2. The first **binding** that matches it. A binding matches the URL (contains) or the `Sec-WebSocket-Protocol` value, for both directions, and bindings are tried top to bottom. **Bind this URL to** in the message detail adds one for that URL.
3. **Auto-detect**: among profiles with *Use in auto-detect* on, the only one whose rule or declared opcode decodes the frame. It is remembered for that socket until a profile or binding changes. If several profiles decode the frame, none is chosen and the detail says which ones matched.
4. Otherwise the frame stays undecoded; the Wire and Hex views still work.

The socket list shows `decode: <profile>` for each socket that has one. Nothing is guessed from the wire format alone.

- The detail pane has **Decoded** (lossless JSON: unsafe 64-bit integers as `{"$number": "…"}`, bytes as `{"$bytes": …}`, enums as `{"$enum": …}`), **Wire** (field numbers and wire types, no schema needed) and **Hex** views.
- Precedence: an enabled **auto-decode rule** (top-level varint field = value → type), then the **opcode** the schema declares.
- **Frame prefix** (radio buttons in the Decoders tab, per profile): *Detect* (below), *Always skip 4 bytes*, or *None*.
- **Opcode prefix:** with *Detect*, a frame whose first 4 bytes (big-endian) are an opcode declared in an enum value comment (`// opcode: 1002`, `// request: X`, `// response: Y`) and whose rest parses is decoded as the request type when sent and the response type when received.
- Auto-decode rules import and export as JSON in the same format as Proto Inspector; *Remove all rules* clears the list. Profiles, bindings, schema paths, settings and rules are saved in `%LOCALAPPDATA%\ws-inspector\proto.json`. An older single-profile file opens as one profile named Default; once saved, the new format does not open in older builds. *Export JSON* adds a `protobuf` object to each binary frame, decoded with the profile of that frame's socket: `profile`, `resolution` (`bound`, `auto`, `ambiguous`, `none`), `status`, `type`, `source`, `opcode` and `json` or `error`.

The host filter takes `host` or `host:port` (a host also matches its subdomains), comma-separated. Leave it empty to target every connection. Stall and cut apply to targeted connections even while impairment is off.

The log is kept in memory only (50 000 entries) until you export it. It can contain tokens and personal data.

## Try it locally

```powershell
cargo run --release -p wsi-echo
```

This serves the RTT test page on `http://localhost:8080/` and `https://localhost:8443/`. The HTTPS certificate is self-signed, so accept the warning once in the tool's browser. The page pings every second and shows RTT, lost, out-of-order and duplicate counts, and reconnects on its own. Query options: `interval`, `pad`, `label`, `ws`, `iframe`.

## Scripts

| Script | What it does |
|---|---|
| `run.bat` | Opens the window; builds first only if a binary is missing. `run.bat demo` also starts the echo server. |
| `build.bat` | Release build into `target\release`; `build.bat test` also runs the tests. |
| `release.bat` | Portable build into `dist\` (C runtime linked in): `ws-inspector.exe` only. Copy it to any Windows PC with Chrome or Edge and open it. `dist\` is git-ignored. |

## Project structure

```
ws-inspector/
|- Cargo.toml            workspace and shared dependency versions
|- run.bat build.bat release.bat
|- crates/
|  |- core/              capture model: Store (log, connections), message-fault rules
|  |- netsim/            local HTTP proxy that delays, throttles, drops, stalls and cuts bytes
|  |- browser/           launches Chrome/Edge, CDP capture, injected WebSocket wrapper (inject.js)
|  |- proto/             protobuf decoding: profiles and bindings (registry), .proto loading, wire view, opcode prefix, auto-decode rules, JSON
|  `- gui/               egui desktop app (binary ws-inspector); proto_ui.rs is the Decoders tab
|- tools/
|  |- echo-server/       test server: RTT page over HTTP(S) and a WebSocket echo
|  `- test-page/         the RTT test page (embedded into echo-server)
|- tests/e2e/            end-to-end tests against a real headless Chrome or Edge
|- docs/images/          screenshots used in this README
```

Dependencies point one way: `gui` uses `browser`, `netsim`, `proto` and `core`; `browser` uses `core`; `netsim` and `proto` stand alone.

## Tests

```powershell
cargo test --workspace -- --test-threads=1
```

`tests/e2e` runs one test per verification step of the plan, plus the window flow, against a real headless Chrome or Edge. It skips when neither is installed. Run single-threaded, because several tests measure latency.

## Limits

- Only the browser the tool starts can be inspected. The DevTools port listens on 127.0.0.1, and any local process can drive that browser while it runs.
- Message rules do not apply inside Web Workers or Service Workers; capture does.
- A page can detect the `WebSocket` wrapper, and replayed downstream events have `isTrusted === false`.
- A rule's delay can reorder messages relative to undelayed ones; that is the point of an application-level delay.
