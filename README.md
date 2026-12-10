# Agent

A small coding agent in Rust. One crate, one explicit agent loop, a [GPUI](https://www.gpui.rs) workbench shared by the native and browser clients, SQLite persistence, and end-to-end encrypted MessagePack over WebSockets. Hosted model APIs use their own HTTP protocol inside the model adapter.

The desktop and browser both run the workbench in `src/ui.rs`. A blocking native adapter and an async browser adapter carry the same requests and responses. The agent can query clients for state or ask the user a question. A client-only build excludes the daemon and its dependencies.

## Run locally

Install Rust through rustup and the native C/C++ build tools for your platform. The checked-in toolchain is Rust 1.100, which the GPUI snapshot (`gpui-pre`) requires. On Windows, install the Visual Studio C++ build tools. SQLite is bundled. Linux GUI builds need the X11/Wayland, xkbcommon, fontconfig, and Vulkan development libraries.

```text
cargo install --locked trunk
rustup toolchain install nightly-2026-12-08 --profile minimal --target wasm32-unknown-unknown
rustup run nightly-2026-12-08 trunk build --release
cargo build --locked --bin agent
./target/debug/agent
```

The resulting `agent` executable contains the native UI, daemon, web server, WebSocket RPC server, and built browser assets. Copying that executable is sufficient to run it from another folder; it creates its persistent `data/` directory automatically. The local native UI stores its pairing in the daemon database, so it needs no `client.toml`. `agent ui [DATA]` opens the native UI and starts the daemon if needed. API keys are entered in Settings.

To run only the daemon, without opening a native window:

```text
agent serve [DATA]
```

To open the native UI, using the running daemon if present:

```text
agent ui [DATA]
```

On Windows, `start.ps1` rebuilds the optimized, compressed browser bundle, then links it into a release build of `agent.exe` and runs `agent.exe ui data`. It stops if either build fails, rather than launching an older browser build. Run it with `powershell -ExecutionPolicy Bypass -File start.ps1`. A daemon started by the UI runs in the same process and ends when that window closes; an already running headless daemon is reused.

Project tabs sit above the conversation pane. The left sidebar starts directly below the title bar and shows only the selected project's chats. Each tab opens its latest chat on the first visit and remembers the last chat you opened and your unsent draft while the window is open. Clipmaxxer 9000 names a new chat after its first message. The window follows the OS light or dark theme. Amber marks only work in progress and questions waiting for you. Tool runs appear individually while the agent is working. When the turn ends, they fold into a single summary you can expand. Select any individual run to see its input and output.

You can send follow-ups while a chat is working. Up to 16 messages per chat wait in the queue and start as separate turns in the order they were sent. Remove a message from **Queued messages** before its turn starts. If you stop the run, it fails, or the daemon restarts mid-run, unsent messages stay saved; choose **Resume queue** to continue. On the CLI, `send` queues the same way, `open` shows pending messages and their IDs, and `resume-queue` and `remove-queued` manage them.

Use **+** in the title bar and choose **New project** or **New thread**. New threads go in the selected project. New project opens a folder picker: type a path and the folders inside it are listed and narrowed as you type; Tab or a click opens a folder and Enter selects it. The daemon lists the folders, so the picker browses the agent's computer even when the window runs elsewhere. After selecting a folder, review the suggested name and path in the **Add project** dialog. The project is created only when you click **Add project**.

The title bar's **Search** button opens a dialog that matches thread titles in the selected project. Click a result or press Enter to open the first match. Open the full-window **Settings** page from the gear button and use the **X** next to its title to return to your chat.

Right-click a project tab or a thread in the sidebar, choose **Delete**, and confirm. Deleting a project also deletes its threads; deleting a thread removes its conversation history. The project folder and the agent's shared memory are kept. Running threads and projects with a running thread cannot be deleted.

Device profiles contain the shared secret. Transfer them privately. On Unix, pairing restricts the data directory to mode 0700 and writes new profiles as 0600. On Windows, keep the data directory and profile in a location with a private ACL.

The CLI exposes the same API, for example:

```text
agent project client.toml example /absolute/path/on/daemon
agent thread client.toml 1 "Inspect the project" sol
agent send client.toml 1 "Read AGENTS.md and explain this project."
agent open client.toml 1
agent cancel client.toml 1
agent model client.toml 1 opus
```

Use Windows paths on a Windows daemon. `agent help` lists all commands.

## Reading project files

`read_file` returns complete, numbered UTF-8 lines from a project-relative path. Its response budget defaults to 8 KiB even when `line_count` is set. If the budget clips the requested range, use the response's `start_line` and `line_count` to continue. Set `max_bytes` (1,024–32,768 bytes) to read more at once or to fit a long line. A line that exceeds the maximum must be inspected in smaller chunks with `run`.

## Web search and image tools

- `web_search(query, count?)` searches the public web using [DuckDuckGo’s HTML search](https://html.duckduckgo.com/html/) and needs no API key. It returns titles, source URLs, and short snippets (five by default, up to ten) without opening result pages. Queries go to DuckDuckGo, so leave secrets out of them. If DuckDuckGo requires human verification or rate-limits the daemon, the tool reports an error.
- `attach_image(path, caption?)` copies a bounded image preview into the current thread. Use a project-relative PNG, JPEG, WebP, or GIF (first frame only). The preview stays available even if the original file changes or disappears, and it is removed when the thread is deleted. The tool does not send pixels to the model. Desktop and browser clients automatically fetch each preview when it comes into view in the transcript; offscreen previews do not download. Other clients can use the message’s `attachment` metadata and request the bytes with `GetAttachment { thread, attachment }`.
- `view_image(path)` lets a vision-capable model inspect a project-relative PNG, JPEG, WebP, or GIF. Animated images supply only their first frame. The daemon bounds file and pixel sizes, resizes large images, strips metadata, and sends the pixels to the selected model endpoint. It keeps up to four recent attachments in memory during a run, does not replay them on model fallback, and stores only a text result in the transcript. Call the tool again in a later turn if the model needs the pixels again.

## Memory belongs to the agent

`data/memory.sqlite` starts with **no application-defined tables**. There is no notes schema, vector store, automatic indexing, or migration layer. The `MemoryStore` interface has one method: execute a list of SQL statements and return results. The `memory_sql` tool exposes it to the model.

The agent can inspect `sqlite_schema`, create tables, change their structure, create indexes or FTS5 tables, and replace its organization as it learns. A batch executes in a transaction. Failed batches roll back. Results, SQL execution time, and value sizes are bounded. Each array item is one statement, without bind parameters or trailing comments.

Both SQL tools accept optional `max_bytes` from 1,024 to 32,768, defaulting to 8,192. This bounds the complete JSON response, including every result in a memory batch. Results list column names once followed by row arrays, with at most 100 rows per statement. Rows that do not fit are omitted and set the result's `truncated` flag. Text cells over 4,096 UTF-8 bytes return an object with `text` (a complete-character preview), `truncated: true`, and `bytes` (the original byte length). Oversized column metadata produces an error; failed memory batches roll back. Use SQL filters, aggregates, `LIMIT`, and `substr` previews to keep results small, and fetch specific records when needed.

There is one memory database for every thread in every project, so what the agent learns in one project is available in the others. The system prompt names the thread's project, and asks the agent to record which project a memory concerns when it is project-specific. Concurrent runs can write to it, so it uses SQLite's WAL mode. Earlier versions kept one file per project in `data/memory/`; those files are left in place but no longer read. Messages, projects, device authorization, and the usage ledger live separately in `app.sqlite`. The SQL memory connection disallows attaching other databases and loading extensions. Conversation history is still the harness's durable short-term record; the agent decides what working notes and long-term knowledge to retain in its own database. Nothing automatically copies the entire memory database into prompts.

## App state and thread messages

The agent has three tools for app state and threads:

- `app_sql(sql, max_bytes?)` queries projects, threads, conversation history, usage, and inboxes. Reuse known schemas; discover unfamiliar columns with `SELECT * FROM app_threads LIMIT 0` (substitute the view needed). Full definitions are available through `SELECT name,sql FROM app_schema`. Each query runs against an isolated, read-only snapshot of the public views; authentication records and opaque provider continuation data are excluded. SQL execution and results have the same bounds as memory queries.
- `send_thread_message(thread_id, text)` queues a persistent message to another thread and returns its message ID. The harness supplies the sender's thread ID. Messages may cross projects on this daemon; they contain up to 16 KiB of text.
- `spawn_thread(title, task?)` creates a thread in the current project with the same model and thinking level. For example, ask “Create a thread called API review and have it review our error handling.” Omit the task to create an idle thread. With a task, the new thread starts an independent run and gets the task as an attributed message from the parent, not as a user message. The tool returns the new thread ID and whether it started. The thread appears in the project sidebar and can be opened or stopped like any other thread.

The agent is instructed to spawn only when explicitly asked or approved in the current user turn. The daemon rejects spawn calls during delegated runs and allows up to three new threads per user turn. A task requires a free slot under the daemon's four-run limit; if all slots are occupied, no thread is created for that task. Each started thread has its own run budget and does not stop when the parent finishes or is stopped. Threads share the project directory, so avoid overlapping edits.

The public views are `app_projects`, `app_threads`, `app_messages`, `app_usage`, `app_inbox`, and `app_schema`. For example:

```sql
SELECT id, project, title, state FROM app_threads;
SELECT sender, recipient, text, created_at FROM app_inbox WHERE delivered_message IS NULL;
```

Queued messages appear in the recipient's conversation with the role `thread`, a message ID, sender thread, and timestamp. Running threads receive up to 32 pending messages before their next model call; idle threads receive them when resumed. `send_thread_message` does not start a run. Delivery appends the message to history and records its delivery in one transaction, so reopening the daemon does not deliver it twice. Messages are attributed agent data rather than user instructions. Recipients can reply with the same tool.

## Models and cost

`ModelProvider` is independent of the agent loop. Four API formats are supported: OpenAI-compatible Chat Completions (`api="openai"`), Responses (`api="responses"`), Anthropic Messages (`api="anthropic"`), and Gemini Interactions (`api="gemini"`). Models must support function calling to use software tools. Another API format requires another adapter; the loop and client stay the same.

Model discovery is automatic for OpenAI, Anthropic, Google, DeepSeek, Moonshot/Kimi, Z.ai/GLM, Mistral, and Meta. Enter a provider's API key under **Settings** in the window. The key is sent to the daemon over the encrypted device connection and saved in `app.sqlite`, outside the public `app_` views the agent can query; clients only learn whether a key is set. Alternatively, set the provider's variable in the daemon's environment: `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `DEEPSEEK_API_KEY`, `MOONSHOT_API_KEY`, `ZAI_API_KEY`, `MISTRAL_API_KEY`, or `META_API_KEY`. A saved key takes precedence. Clients are offered only models whose provider has a key (models with an empty `key_env` are always offered). Saving a key starts discovery for that provider right away. Any paired client can change keys, and the agent's process tool runs as the daemon's user, so treat the data directory and every paired device as holding your keys. The daemon discovers models at startup and refreshes hourly. New models appear in connected clients without config edits, rebuilding, or restarting. Grok is excluded.

Discovery uses provider model-list APIs and [Models.dev](https://models.dev) capability/pricing metadata. If a provider cannot list models, its public metadata supplies the list. Known non-tool, non-text, and specialized media models are filtered out. Providers that omit capabilities can still return unverified candidates; appearing in the list does not prove inference access or API compatibility. Discovery makes no inference requests. Only provider requests receive API keys; the public metadata request contains no credentials, projects, or conversation data.

The model catalogue is cached in `app.sqlite` and loaded before network discovery. Refresh failures retain cached models. Twenty bundled profiles provide initial defaults; [`config.example.toml`](config.example.toml) contains their IDs, endpoints, estimated rates, and sources. Explicit profiles take priority and can customize provider options and pricing. Bundled providers missing from an existing config are added in memory at startup; config files are not rewritten. Discovered names use `provider/model-id`, for example `openai/gpt-6.2-sol` unless a configured alias such as `sol` already refers to it. Provider access and a compatible API are still required. Custom OpenRouter and local servers can be configured with the compatible adapters, any model ID, and an empty `key_env` for unauthenticated local servers.

Meta's bundled profiles are `muse` (Muse Wonder 1.0), `muse-spark` (Muse Spark 1.3), and `muse-ember` (Muse Ember 1.1), using the [Meta Responses API](https://dev.meta.ai/docs/protocols/responses) with encrypted reasoning replay. Discovery adds other tool-capable Meta API models, including older Spark and Ember versions and Spark Contributor variants. The Max thinking level sends `max` for Wonder, Ember, and standard Spark 1.3, and `xhigh` for older Spark and Contributor variants. Contributor variants use Meta's discounted training-data mode; choose one explicitly if wanted. Image generation, transcription, and segmentation models are excluded. Self-hosted Meta models, including Llama, Muse Glimmer, and Muse Spark Open, can use a compatible custom endpoint.

Choose a model when creating a thread, or use the **Model** selector above an existing conversation. Changes are allowed only while the thread is idle. History, memory, and accumulated costs are preserved. The CLI equivalent is `agent model client.toml THREAD_ID MODEL_PROFILE`. Clients receive profile names and display labels, without API keys, endpoints, or rates.

The **thinking** selector beside it sets how hard the model thinks: Low, Medium, High (the default) or Max (`agent effort client.toml THREAD_ID LEVEL`). The levels name no provider; each model profile turns the chat's level into its provider's own reasoning setting when called, so a chat keeps its level when it moves to another provider's model. Claude models get adaptive thinking with `output_config.effort` (Max is `max`); OpenAI Responses models get `reasoning.effort` (Max is `xhigh`); Gemini gets `thinking_level` (Max is `high`). Where the provider offers one, a readable summary of the reasoning is requested (Claude's summarized thinking, OpenAI's reasoning summary) or read (`reasoning_content` from DeepSeek and similar servers), saved with the reply, and shown as a collapsed **Thought**. The provider's reasoning itself is replayed only to the model that produced it; after a move to another model, the summary goes along as plain-text notes. Models with no reasoning setting (chat-completion servers, `api = "openai"`, and Claude models older than 4.6) get the harness's own thinking instead: Medium writes a plan before acting, High also reviews and corrects it, and Max also thinks again after every round of tool results, each pass an extra model call. A profile's `thinking` table, for example `thinking = { low = "low", medium = "medium", high = "high", max = "high" }`, gives a model its provider's names for the levels (sent as `reasoning_effort` on chat-completion servers); a level the table leaves out falls back to the harness's thinking. Reasoning counts against `max_output_tokens`, which the example config sets to 32,000.

When a provider refuses a call for lack of credits (Anthropic's low credit balance, OpenAI's `insufficient_quota`, a 402, and similar), the run moves the chat to the next model in the fallback order (set it under **Settings → Fallback order**; the config's `fallback` list is the starting order) that comes from another provider with a key, wrapping around to the top of the list, and retries the call there. The chat keeps its thinking level and history, the transcript notes the switch, and the chat stays on the new model afterwards. Rate limits are not treated as running out of credits. If no listed model qualifies, the run stops with the provider's error.

`options` supplies other provider-specific request fields; the thread's thinking level overrides any thinking setting in them. Opaque assistant continuation data is retained and replayed only to its originating model profile. When switching models, earlier tool calls and results become text context; encrypted reasoning and provider signatures are not forwarded to the new model. No API keys are stored in conversation history.

Rates use **integer micro-USD per million tokens**: `2_000_000` means $2 per million. Each completed model call records token categories, the applicable pricing snapshot, and an integer nano-USD cost. Output totals include billable reasoning tokens exactly once. Optional `long_context` rates apply above a configured input threshold. Discovery fills missing prices and output limits from metadata, including prices for the Kimi presets. When prices remain unavailable, calls still record tokens and an `unpriced_calls` count, and the UI shows the known subtotal **+ unknown**.

Each step resends the model-facing history. At the start of a turn, if at least 256 KiB of additional older history can be dropped, the agent replaces it with a bounded checkpoint of selected excerpts: earlier decisions and status, edits, command results, and possible open issues. All user and attributed inbox messages are kept verbatim, as are the three newest user turns (including the current turn). The full saved transcript is unchanged. This is a size heuristic, not a guarantee that a very large recent turn or user history fits a provider's context window.

Between checkpoints, requests generally extend the previous prefix so providers that cache automatically can reuse it. Cached input often costs much less than regular input. Claude caches only what a request marks, so each Claude request marks the system prompt and the end of the conversation; the cache lasts five minutes after its last use. A profile's `cache_key_field`, set to `prompt_cache_key` for the OpenAI profiles, sends the chat's own cache key so its requests can reach a server that already holds its cache. A checkpoint rewrites the older prefix; switching models, including a fallback, or changing a chat's thinking level also reduces cache reuse.

The supplied rates were checked on December 7, 2026 (Meta on December 9); update them for your model, account, speed tier, cache duration, and region. DeepSeek presets use peak rates. Totals are estimates, not a reconciliation of provider invoices. Failed or unparseable responses may have incurred charges that cannot be recovered from the response.

`run_budget_nanousd` is a spending threshold checked between model calls; it can overshoot by one call and covers only priced calls. `max_steps` (100 for new daemons) and `max_output_tokens` also bound each run, including calls with unknown prices. To change the step limit on an existing daemon, edit `max_steps` in its `config.toml` and restart it. There are no automatic retries of billable model requests. A provider call times out after 10 minutes; Stop takes effect after an in-flight call returns and its usage is recorded.

## Browser: the same GPUI workbench

The daemon serves both the workbench at `/` and encrypted WebSocket RPC at `/rpc` on its configured `listen` address (default `127.0.0.1:7443`). **Trunk is a build tool only; you don't need to run `trunk serve`.** Build the browser bundle from the checkout:

```text
cargo install --locked trunk
rustup toolchain install nightly-2026-12-08 --profile minimal --target wasm32-unknown-unknown
rustup run nightly-2026-12-08 trunk build --release
```

The GPUI web dependency requires nightly; native builds still use Rust 1.100. Browser builds default to release mode in `Trunk.toml`. The native build precompresses the WASM download and serves it with standard HTTP gzip, which the browser decodes directly. Build the browser first, then rebuild `agent`: the HTML, JavaScript, WASM, icons, manifest, and service worker are embedded into that executable. No browser folder is needed at runtime. `start.ps1` performs both builds in order on every run. An explicit `web_dist` setting remains available for development; without it, the daemon serves only its embedded bundle.

The web app prefers WebGPU when the browser can provide an adapter and otherwise starts with WebGL2. Plain HTTP on a VPN address normally uses WebGL2 because browsers require a secure context for WebGPU.

On phone-sized browser views, the hamburger button opens the chats as an overlay. Selecting a chat or tapping outside closes it. The native desktop layout keeps its sidebar. The web layout follows the visible viewport, so the composer moves above the software keyboard and device safe areas.

The web app includes a standalone manifest and home-screen icons. On HTTPS or localhost it registers a service worker that caches only the app shell and public assets, never RPCs, chats, or keys. Browser PWA installation and service-worker features require a secure origin; the existing VPN HTTP link continues to work as a regular web app. See [PWA installation requirements](https://developer.mozilla.org/en-US/docs/Web/Progressive_web_apps/Guides/Making_PWAs_installable). When served securely, use Safari's **Share → Add to Home Screen** to install it.

In another terminal, run `agent pair` (or `.\target\release\agent.exe pair` on Windows after running `start.ps1`). It reads `data/config.toml`, picks the next free name (`browser`, `browser-2`, …), and prints a QR code and link. It uses `pair_ws_url` when set, otherwise the primary listener. With the default config the link opens `http://127.0.0.1:7443/`. To choose a different directory or name, use `agent pair DATA` or `agent pair DATA NAME`. To write a native profile instead, use `agent pair --output client.toml`, which defaults to the primary listener.

Open the printed link. It contains the WebSocket endpoint, device ID, and symmetric key in its fragment; no TOML file is created unless you ask for one. The app imports the profile and removes the fragment from the address bar. After authenticating the daemon, it saves the profile in this browser's local website data. On your phone, use a regular Safari tab and keep website data enabled. Later, open the same address (for example, `http://10.25.0.4:7443/`) while on the VPN: reloads and new tabs reconnect using the saved key without scanning again. Clearing website data or using another browser or origin requires pairing again. A web app added to the iPhone Home Screen keeps its own website data, separate from Safari: open it, paste the link into its **Pair this device** form, and tap **Connect**. If storage is blocked, the app reports that the connection could not be saved. **Settings → Device connection** explains where the key is kept. The code and link are secrets, not single-use invitations: keep both private. Running `agent pair` again makes a new device without replacing an old one. Revoke an unused device with `agent revoke data NAME`; the saved key will then be rejected on subsequent requests, even if Safari still has it.

### Listen on a VPN interface

To keep local access and also accept connections on a specific VPN interface, set `listen_extra` in `data/config.toml` and restart the daemon:

```toml
listen = "127.0.0.1:7443"
listen_extra = ["10.25.0.4:7443"]
```

Use an IP assigned to the daemon's machine. The VPN must be up when the daemon starts. Both listeners serve the same UI and encrypted RPC. Native clients can use `ws://10.25.0.4:7443/rpc` directly.

For a browser on a trusted VPN such as WireGuard, you can opt into direct IP pairing without HTTPS. Add these top-level settings alongside the listeners above:

```toml
pair_ws_url = "ws://10.25.0.4:7443/rpc"
allow_vpn_http = true
```

After building the browser bundle and starting the listener, run `agent pair`. The QR link starts with `http://10.25.0.4:7443/#pair=`. On your phone or other device, **join the VPN before opening or scanning the link**. No domain name, TLS certificate, or reverse proxy is needed. If the page itself won't load, check the VPN route and whether the daemon's firewall allows TCP port 7443 from the VPN.

If iPhone Safari reports “Navigation failed because the request was for an HTTP URL with HTTPS-Only enabled”, it blocked the link before contacting the daemon. Copy the complete QR link and paste it directly into Safari's address bar, including `http://` and the pairing fragment. Some iOS versions also expose **Settings → Apps → Safari → Privacy & Security → Not Secure Connection Warning**; turning it off applies to all sites. [Safari HTTP navigation workaround](https://fritz.com/en/apps/knowledge-base/FRITZ-Box-6860-5G/4375_safari-reports-https-only-user-interface-cannot-be-called-up). If direct navigation is still blocked or the setting is unavailable, use the HTTPS/WSS setup below.

This opt-in requires an explicitly bound private IPv4 address; the page and WebSocket must use the same IP and port. The page uses HTTP; RPCs still authenticate and encrypt with Noise. The VPN must carry the traffic end to end to the daemon's machine: outside the VPN, an impostor serving the same IP could obtain the QR key from the page. For other remote access, use HTTPS/WSS.

### Serve HTTPS directly on a VPN IP

Agent can serve HTTPS and secure WebSockets from the same listener, without a reverse proxy. Keep the main `listen` address for the local desktop. For example, with VPN IP `10.25.0.4`, use [mkcert](https://github.com/FiloSottile/mkcert) once to create a certificate with that exact IP in its Subject Alternative Names (SANs). From the checkout, with an existing `data` directory:

```powershell
mkcert -install
mkcert -cert-file .\data\agent-cert.pem -key-file .\data\agent-key.pem 10.25.0.4
```

Set or replace `pair_ws_url` among the **top-level** settings of `data/config.toml`, before any table headers:

```toml
pair_ws_url = "wss://10.25.0.4:8443/rpc"
```

Add this table (for example, at the end of the config):

```toml
[https]
listen = "10.25.0.4:8443"
cert = "agent-cert.pem"
key = "agent-key.pem"
```

The files are PEM, relative to the data directory. With an existing CA, provide the server's leaf certificate followed by any intermediates in `cert`, and its matching, unencrypted private key in `key`. No client TLS certificate is required; Agent still authenticates all RPCs with Noise. Rebuild and restart Agent to enable the listener; restart after renewing certificates. The VPN interface must be up, and the firewall must permit TCP 8443 on it. `allow_vpn_http` is not needed for HTTPS; remove the old plaintext VPN listener from `listen_extra` if you no longer use it. Restrict access to the server private key, and never send it to a client device.

#### HTTPS only with a public certificate

A certificate can cover both the LAN and VPN hostnames. For names pointing to private IPs, use DNS-01 validation with your certificate authority, then provide its PEM chain and matching private key. For example:

```toml
https_only = true
allow_vpn_http = false
pair_ws_url = "wss://pc.vpn.example.net:8443/rpc"

[https]
listen = "127.0.0.1:8443"
listen_extra = ["10.25.0.4:8443", "192.168.1.6:8443"]
cert = "https/fullchain.pem"
key = "https/privkey.pem"
```

`https_only` disables every plaintext listener, including `listen` and `listen_extra`. The desktop connects to the primary HTTPS listener and verifies its certificate against the hostname in `pair_ws_url`, so that hostname must be covered by the certificate. Extra HTTPS listeners use the same certificate. Remote devices need working DNS for the chosen hostname. Restart after certificate renewal; manual DNS validation also requires fresh TXT records when renewing.

#### Trust the CA on iOS and add the PWA

1. Run `mkcert -CAROOT` on the computer that issued the certificate. Transfer only `rootCA.pem` to the iPhone using a trusted method such as AirDrop or Files, with a `.crt` extension if needed. **Do not transfer `rootCA-key.pem` or `agent-key.pem`.** Trust only a CA you control: it can sign certificates for other sites, too.
2. Open the CA certificate on the iPhone. In **Settings → Profile Downloaded** (or **General → VPN & Device Management**), install the profile. Then go to **Settings → General → About → Certificate Trust Settings** and turn on full trust for that root. See [Apple's certificate trust instructions](https://support.apple.com/en-us/102390).
3. Join the VPN and open `https://10.25.0.4:8443/` in Safari. It must load without a certificate error. Use **Share → Add to Home Screen**. The Home Screen app uses the same iOS trust settings; it does not need a separate certificate or profile.
4. Run `agent pair` on the server (on Windows, `.\target\release\agent.exe pair`). Open Agent from its Home Screen icon and paste the complete new HTTPS pairing link into **Pair this device**. The Home Screen app keeps its pairing separately from Safari, and a pairing saved under the old HTTP origin does not carry over.

### Pair a remote browser through an HTTPS reverse proxy

Use a hostname the phone can reach. Put a **trusted HTTPS** endpoint in front of the daemon, with WebSocket forwarding enabled. Point it at `http://127.0.0.1:7443` for both the page/assets and `/rpc`; it does not need to host any static files or be reachable outside the VPN. Save its WebSocket URL once at the top of `data/config.toml`:

```toml
pair_ws_url = "wss://agent.example.net/rpc"
```

Then run `agent pair` and scan the QR code. The CLI rereads the setting on each invocation; changing it doesn't require a daemon restart. The QR opens `https://agent.example.net/`. For a one-off override use `agent pair DATA NAME WS_URL`, and if the page is at a different address, append `--qr WEB_URL`. Without the explicit VPN opt-in above, plain HTTP/WS is allowed for browser pairing only on loopback. HTTPS/WSS trust protects the web app download separately from symmetric device pairing, which does not use client certificates. A relay cannot decrypt the Noise payload, but a server that can replace the app's code must be trusted. The layout is still the desktop workbench, not a phone-specific UI.

## Remote clients and encryption

Each pairing generates a fresh random 256-bit symmetric key. The CLI, desktop, and web clients all authenticate the daemon and encrypt their RPCs using Noise `NNpsk0` (X25519, ChaCha20-Poly1305, BLAKE2s), with fresh ephemeral keys per connection. The daemon decrypts the RPC to run it. The protocol does not hide the lookup ID, traffic size, or timing, and does not encrypt local databases or model-provider traffic at this layer. All paired devices have full daemon access. Run `agent revoke data NAME` to reject that device's future requests.

The underlying four-byte length and versioned MessagePack `Packet` are carried unchanged inside authenticated records, with an 8 MiB limit and one RPC per WebSocket connection. There is no plaintext RPC or legacy TLS fallback. Upgrade daemon and clients together. If upgrading from certificate pairing, **re-pair each client** and replace its old profile; keep the existing `data/` and config. Old certificate files and device rows are no longer used. Runs continue when clients disconnect; clients poll once a second for status, messages, and client queries.

The daemon allows up to four concurrent runs, including multiple threads in the same project. Each thread can run only once at a time. Threads in the same project share a working directory, so coordinate edits to avoid interfering with each other. The process tool runs programs as the daemon's OS user. File-path checks and memory SQL restrictions do **not** constitute an OS sandbox.

## Querying clients

The agent has two tools for interacting with connected clients:

- `clients()` lists client IDs, paired device names, platforms, and advertised capabilities.
- `client_query(client_id, kind, question?, choices?)` uses `kind="state"` to read the selected project, thread, and view. `kind="ask"` displays a question to the user, with optional suggested answers and a field for writing a different answer.

Questions show their originating thread. The harness supplies that identity. Choosing a suggested answer submits it; a written answer is submitted with Answer; Dismiss reports a tool error. State replies are client data, while explicit answers are user input. The model receives the result through its normal tool-call history.

The daemon queues a typed `ClientRequest` for a client and waits for its reply through the `Client` interface. Native and browser clients poll over their authenticated WebSocket and dispatch that request to the workbench. There is no listener on the phone or desktop. Replies are correlated with the query and authenticated device; another device cannot answer the query.

State queries time out after 10 seconds; user questions after 10 minutes. Stop cancels outstanding queries. Clients remain responsive while a question is pending, and closing or suspending one expires its presence after 10 seconds without polling. Queries and presence are transient. At most 16 queries may be pending per client.

## iOS

There is no native iOS build. `ios/` contains the earlier Slint scaffolding. For Safari use the browser build above; the phone layout and iOS-specific behavior are not yet validated.

## Read the code

Start with `protocol.rs`, then follow one request through:

1. `client.rs`: the `Agent`, `Client`, and `Clients` interfaces and background client loop.
2. `wire.rs` and `wire/native.rs`: Noise session and frame encoding over WebSockets.
3. `server.rs`: pairing, request handling, and background runs.
   `connected_clients.rs` implements client discovery and queued reverse queries.
4. `agent.rs`: the entire model/tool loop.
5. `model.rs`, `tools.rs`, and `store.rs`: the three concrete boundaries. `catalog.rs` discovers models and merges cached metadata with configured profiles.
6. `ui.rs` and `ui/web.rs`: the shared GPUI workbench and the browser event loop.

The implementation is kept in a single crate, with unit tests at the end of their modules. Integration tests cover a full remote run, bidirectional client queries, and native Responses/Gemini tool continuations and usage accounting. No generated source is checked in. Most dependency volume comes from GPUI and gpui-component; dependencies themselves are outside the one-hour reading target.

```text
cargo fmt --check
cargo test --locked --no-default-features --features host
cargo check --locked --no-default-features --features ui
cargo clippy --locked --all-targets -- -D warnings
cargo +nightly-2026-12-08 check --locked --target wasm32-unknown-unknown --no-default-features --features web --bin agent-web
```

Tests use fake model responses and real local WebSocket connections. They do not call paid APIs. CI defines Windows, macOS, and Linux checks; running that CI still requires hosting this folder as a repository.

To try the window without a daemon, keys, or model calls, run it against an in-process fake agent. Pass `running` to show a run in progress or `question` to show a question from the agent:

```text
cargo run --locked --example ui_preview
cargo run --locked --example ui_preview -- running
```

With the `snapshot` feature, `AGENT_UI_SNAPSHOT` saves the window's frame to a PNG and quits. It renders offscreen, so it also works over remote sessions without a visible desktop:

```text
AGENT_UI_SNAPSHOT=target/question.png cargo run --locked --features snapshot --example ui_preview -- question
```
