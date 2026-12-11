# Agent

A small coding agent in Rust. One crate, one explicit agent loop, a [GPUI](https://www.gpui.rs) workbench shared by the native and browser clients, SQLite persistence, and MessagePack over TLS WebSockets, authenticated by device pairing. Hosted model APIs use their own HTTP protocol inside the model adapter.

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

The executable contains the desktop UI, daemon, and browser bundle. Copy it to another folder to run it there. The daemon serves only HTTPS, so it needs a certificate before it starts. `agent init data` writes `data/config.toml`:

```toml
url = "wss://pc.vpn.example.net:8443/rpc"    # what devices dial; the certificate must cover this host
listen = ["127.0.0.1:8443", "10.25.0.4:8443"] # the desktop window dials the first
cert = "https/fullchain.pem"                 # PEM chain, leaf first, relative to data/
key = "https/privkey.pem"                    # its unencrypted private key
max_steps = 100
max_output_tokens = 32000
run_budget_nanousd = 5_000_000_000           # $5 per run
```

Put the certificate and key where `cert` and `key` point, then start the app. It stores the local desktop's pairing in the daemon database. Enter API keys in **Settings**.

Use `agent ui [DATA]` to open a desktop window. The supervisor runs one daemon per data directory and connects each window to it. `agent serve [DATA]` starts the supervisor in the foreground for headless use. Closing desktop windows leaves the daemon running. Use `agent stop [DATA]` to stop it and close its windows.

On Windows, run `powershell -ExecutionPolicy Bypass -File .\start.ps1` from the repository root to build the release and open a window. Add `-BuildOnly` to build without launching.

### Restart or update

With the app running, run one of these commands from the repository root on Windows. Each command rebuilds `agent.exe` and the embedded browser bundle before applying the update.

| Command | What restarts |
| --- | --- |
| `powershell -ExecutionPolicy Bypass -File .\start.ps1 -Restart daemon` | The daemon. Open desktop windows reconnect automatically. |
| `powershell -ExecutionPolicy Bypass -File .\start.ps1 -Restart ui` | All open desktop windows. |
| `powershell -ExecutionPolicy Bypass -File .\start.ps1 -Restart all` | The daemon and all open desktop windows. |

If you already built the update, run `restart` from the new executable. This command restarts the daemon for the default `data` directory.

```powershell
.\target\release\agent.exe restart data daemon
```

Replace `daemon` with `ui` or `all` to select the other restart modes. Use the same data directory you passed to `agent ui` or `agent serve`. On Windows, if you started the supervisor with foreground `agent serve`, build the update at a separate path and run `restart` from that executable.

To restart the supervisor itself, run `agent stop DATA` and then `agent ui DATA` or `agent serve DATA`. For desktop launches, the supervisor log is at `DATA/.supervisor/supervisor.log`.

On Windows, point any program-based inbound firewall rule for the daemon at `DATA/.supervisor/supervisor.exe`. The supervisor uses that path for the daemon across updates. Restart the supervisor once when upgrading from a build that used a different daemon path for each update.

### Desktop workbench

Project tabs sit above the conversation pane. The left sidebar starts directly below the title bar and shows only the selected project's chats. Each tab opens its latest chat on the first visit and remembers the last chat you opened and your unsent draft while the window is open. Clipmaxxer 9000 names a new chat after its first message. The window follows the OS light or dark theme. Amber marks only work in progress and questions waiting for you. Tool runs appear individually while the agent is working. When the turn ends, they fold into a single summary you can expand. Select any individual run to see its input and output.

You can send follow-ups while a chat is working. Up to 16 messages per chat wait in the queue and start as separate turns in the order they were sent. Remove a message from **Queued messages** before its turn starts. If the daemon restarts mid-run, the running thread resumes on its own when the daemon starts again and its queued messages follow it; if its model is no longer available it stops instead, with queued messages kept. If you stop the run or it fails, unsent messages stay saved; choose **Resume queue** to continue. On the CLI, `send` queues the same way, `open` shows pending messages and their IDs, and `resume-queue` and `remove-queued` manage them.

Use **+** in the title bar and choose **New project** or **New thread**. New threads go in the selected project. In **Add project**, pick or type a folder on the agent's computer, enter a name if you want one different from the folder name, and click **Add project**. Click or press Tab to browse into a listed folder. Enter selects the highlighted folder and moves to the name field.

Open the full-window **Settings** page from the gear button and use the **X** next to its title to return to your chat.

Right-click a project tab or a thread in the sidebar, choose **Delete**, and confirm. Deleting a project also deletes its threads; deleting a thread removes its conversation history. The project folder and the agent's shared memory are kept. Running threads and projects with a running thread cannot be deleted.

Device profiles contain the shared secret. Transfer them privately. On Unix, pairing restricts the data directory to mode 0700 and writes new profiles as 0600. On Windows, keep the data directory and profile in a location with a private ACL.

The CLI exposes the same API, for example:

```text
agent project client.toml example /absolute/path/on/daemon
agent thread client.toml 1 "Inspect the project" openai/gpt-6.2-sol
agent send client.toml 1 "Read AGENTS.md and explain this project."
agent open client.toml 1
agent cancel client.toml 1
agent model client.toml 1 anthropic/claude-opus-5-5
```

Use Windows paths on a Windows daemon. `agent help` lists all commands.

## Reading project files

`read_file` returns complete, numbered UTF-8 lines from a project-relative path. Its response budget defaults to 8 KiB even when `line_count` is set. If the budget clips the requested range, use the response's `start_line` and `line_count` to continue. Set `max_bytes` (1,024–32,768 bytes) to read more at once or to fit a long line. A line that exceeds the maximum must be inspected in smaller chunks with `run`.

## Command approval

Before executing a valid `run` call, the daemon classifies the command locally (no model call). Clearly read-only commands (`git status`/`diff`/`log`, `rg`, `ls`, `Get-Content`, `--version`/`--help`, …) and routine in-project build/test commands (`cargo test`/`check`/`build`/`clippy`, `pytest`, `go test`) run automatically, provided their arguments stay inside the project. Everything ambiguous then goes to a model review (the current request and command details, billed to the thread's usage) unless the user has previously approved the same command, which is remembered and checked first so it costs no model call. Commands the review clears run automatically; approving a command at the prompt remembers it the same way, denials are never remembered.

Destructive or risky commands always prompt, with the reason shown: deletes (`rm`, `Remove-Item`, `git clean`, `git reset --hard`, force-push), writes that truncate or overwrite (`> file` redirects, `Set-Content`/`Out-File`, `cp`/`mv`, `sed -i`), downloads and remote/dynamic execution (`curl`/`wget`, `iex`, encoded PowerShell), and system changes (privilege elevation, registry, killing processes, shutdown). Neither a remembered approval nor a SAFE review can bypass these, and approving one is not remembered, so you are asked each time. When a command needs approval or the review fails, every connected workbench that supports approvals shows the thread, executable, arguments, working directory, and timeout. Workbenches that connect while approval is pending also see the prompt. The first **Run once** or **Deny** response settles the request and dismisses the other prompts. Stopping the run or letting approval time out skips the command. Without a compatible workbench at the start of approval, the daemon returns a tool error. Commands run with the daemon's OS permissions. The local classification is a guardrail against accidental damage, not a sandbox: an automatically approved build or test still executes project code (build scripts and test binaries), just as `edit_file` already writes project files without asking.

## Web search and image tools

- `web_search(query, count?)` searches the public web using [DuckDuckGo’s HTML search](https://html.duckduckgo.com/html/) and needs no API key. It returns titles, source URLs, and short snippets (five by default, up to ten) without opening result pages. Queries go to DuckDuckGo, so leave secrets out of them. If DuckDuckGo requires human verification or rate-limits the daemon, the tool reports an error.
- `attach_image(path, caption?)` copies a bounded image preview into the current thread. Use a project-relative PNG, JPEG, WebP, or GIF (first frame only). The preview stays available even if the original file changes or disappears, and it is removed when the thread is deleted. The tool does not send pixels to the model. Desktop and browser clients automatically fetch each preview when it comes into view in the transcript; offscreen previews do not download. Other clients can use the message’s `attachment` metadata and request the bytes with `GetAttachment { thread, attachment }`.
- `view_image(path)` lets a vision-capable model inspect a project-relative PNG, JPEG, WebP, or GIF. Animated images supply only their first frame. The daemon bounds file and pixel sizes, resizes large images, strips metadata, and sends the pixels to the selected model endpoint. It keeps up to four recent attachments in memory during a run and stores only a text result in the transcript. Call the tool again in a later turn if the model needs the pixels again.

## Memory belongs to the agent

`data/memory.sqlite` starts with **no application-defined tables**. There is no notes schema, vector store, automatic indexing, or migration layer. The `MemoryStore` interface has one method: execute a list of SQL statements and return results. The `memory_sql` tool exposes it to the model.

The agent can inspect `sqlite_schema`, create tables, change their structure, create indexes or FTS5 tables, and replace its organization as it learns. A batch executes in a transaction. Failed batches roll back. Results, SQL execution time, and value sizes are bounded. Each array item is one statement, without bind parameters or trailing comments.

Both SQL tools accept optional `max_bytes` from 1,024 to 32,768, defaulting to 8,192. This bounds the complete JSON response, including every result in a memory batch. Results list column names once followed by row arrays, with at most 100 rows per statement. Rows that do not fit are omitted and set the result's `truncated` flag. Text cells over 4,096 UTF-8 bytes return an object with `text` (a complete-character preview), `truncated: true`, and `bytes` (the original byte length). Oversized column metadata produces an error; failed memory batches roll back. Use SQL filters, aggregates, `LIMIT`, and `substr` previews to keep results small, and fetch specific records when needed.

There is one memory database for every thread in every project, so what the agent learns in one project is available in the others. The system prompt names the thread's project, and asks the agent to record which project a memory concerns when it is project-specific. Concurrent runs can write to it, so it uses SQLite's WAL mode. Earlier versions kept one file per project in `data/memory/`; those files are left in place but no longer read. Messages, projects, device authorization, and the usage ledger live separately in `app.sqlite`. The SQL memory connection disallows attaching other databases and loading extensions. Conversation history is still the harness's durable short-term record; the agent decides what working notes and long-term knowledge to retain in its own database. Nothing automatically copies the entire memory database into prompts.

## App state and thread messages

The agent has three tools for app state and threads:

- `app_sql(sql, max_bytes?)` queries projects, threads, conversation history, usage, and inboxes. Reuse known schemas; discover unfamiliar columns with `SELECT * FROM app_threads LIMIT 0` (substitute the view needed). Full definitions are available through `SELECT name,sql FROM app_schema`. Each query runs against an isolated, read-only snapshot of the public views; authentication records and opaque provider continuation data are excluded. SQL execution and results have the same bounds as memory queries.
- `send_thread_message(thread_id, text)` queues a persistent message to another thread and returns its message ID. The harness supplies the sender's thread ID. Both threads must be in the same project; messages contain up to 16 KiB of text.
- `spawn_thread(title, task?)` creates a thread in the current project with the same model and thinking level. For example, ask “Create a thread called API review and have it review our error handling.” Omit the task to create an idle thread. With a task, the new thread starts an independent run and gets the task as an attributed message from the parent, not as a user message. The tool returns the new thread ID and whether it started. The thread appears in the project sidebar and can be opened or stopped like any other thread.

The agent is instructed to spawn only when explicitly asked or approved in the current user turn. The daemon rejects spawn calls during delegated runs and allows up to eight new threads per user turn. A task requires a free slot under the daemon's eight-run limit; if all slots are occupied, no thread is created for that task. Each started thread has its own run budget and does not stop when the parent finishes or is stopped. Started child threads get a separate Git worktree when one can be created. The tool reports its path or tells you when the child shares the project directory.

The public views are `app_projects`, `app_threads`, `app_messages`, `app_usage`, `app_inbox`, and `app_schema`. For example:

```sql
SELECT id, project, title, state FROM app_threads;
SELECT sender, recipient, text, created_at FROM app_inbox WHERE delivered_message IS NULL;
```

Queued messages appear in the recipient's conversation with the role `thread`, a message ID, sender thread, and timestamp. Running threads receive up to 32 pending messages before their next model call; idle threads receive them when resumed. `send_thread_message` does not start a run. Delivery appends the message to history and records its delivery in one transaction, so reopening the daemon does not deliver it twice. Messages are attributed agent data rather than user instructions. Recipients can reply with the same tool.

## Models and cost

`ModelProvider` is independent of the agent loop. Four API formats are supported: OpenAI-compatible Chat Completions, Responses, Anthropic Messages, and Gemini Interactions. Models must support function calling to use software tools.

The providers are fixed in `PROVIDERS` in `model.rs`: OpenAI, Anthropic, Google, DeepSeek, Moonshot/Kimi, Z.ai/GLM, Mistral, and Meta. Enter a provider's API key under **Settings** in the window. The key is sent to the daemon over the paired TLS connection and saved in `app.sqlite`, outside the public `app_` views the agent can query; clients only learn whether a key is set. Alternatively, set the provider's variable in the daemon's environment: `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `DEEPSEEK_API_KEY`, `MOONSHOT_API_KEY`, `ZAI_API_KEY`, `MISTRAL_API_KEY`, or `META_API_KEY`. A saved key takes precedence. Any paired client can change keys, and the agent's process tool runs as the daemon's user, so treat the data directory and every paired device as holding your keys.

Models come only from discovery. The daemon lists each keyed provider's models at startup and right after a key is saved, and caches the list in `app.sqlite` so it is available before the network answers. A provider whose refresh fails keeps its cached models. Clients are offered only models whose provider has a key. Names are `provider/model-id`, for example `openai/gpt-6.2-sol`. Discovery uses provider model-list APIs and [Models.dev](https://models.dev) capability and pricing metadata; if a provider cannot list models, its public metadata supplies the list. Known non-tool, non-text, and media models are filtered out, and Grok is excluded. Appearing in the list does not prove inference access. Only provider requests receive API keys; the public metadata request carries no credentials or conversation data.

Choose a model when creating a thread, or use the **Model** selector above an existing conversation. Changes are allowed only while the thread is idle. History, memory, and accumulated costs are preserved. The CLI equivalent is `agent model client.toml THREAD_ID MODEL`.

The **thinking** selector sets Low, Medium, High (the default), or Max. Each API turns it into its own reasoning setting; Max becomes the strongest level the model accepts (for example `xhigh` for most Responses models and `max` for Claude). Chat Completions providers and Claude models before 4.6 get no reasoning setting. The CLI equivalent is `agent effort client.toml THREAD_ID LEVEL`. If the provider supplies a reasoning summary, the app shows it as a collapsed **Thought** and includes it as plain text when switching models. Reasoning counts against `max_output_tokens`.

Opaque assistant continuation data is retained and replayed only to the model that produced it. When switching models, earlier tool calls and results become text context; encrypted reasoning and provider signatures are not forwarded. No API keys are stored in conversation history.

Rates use **integer micro-USD per million tokens**: `2_000_000` means $2 per million. They come from Models.dev, including higher long-context rates where listed. Each completed model call records token categories, the pricing snapshot, and an integer nano-USD cost. When prices are unknown, calls still record tokens and an `unpriced_calls` count, and the UI shows the known subtotal **+ unknown**. Totals are estimates, not a reconciliation of provider invoices.

Each step resends the model-facing history. At the start of a turn, the agent can checkpoint older history based on the bytes it can reclaim and the model's estimated context use. Before each model call it can also compact completed tool exchanges and shorten unusually large tool results in the request. It keeps user and attributed inbox messages verbatim. The full transcript retains every tool result.

Between checkpoints, requests extend the previous prefix so providers that cache automatically can reuse it. Claude caches only what a request marks, so each Claude request marks the system prompt and the end of the conversation. OpenAI requests carry the chat's own `prompt_cache_key`. A checkpoint, a model switch, or a new thinking level reduces cache reuse.

`run_budget_nanousd` is a spending threshold checked between model calls; it can overshoot by one call and covers only priced calls. `max_steps` and `max_output_tokens` also bound each run. A call that hits a rate limit or server error is tried up to three times, waiting for the provider's `Retry-After` when given; running out of credits is not retried. You can stop the run while it waits. An in-flight provider call can take up to 10 minutes and Stop takes effect once it returns.

## Browser: the same GPUI workbench

The daemon serves the workbench at `/` and WebSocket RPC at `/rpc` over HTTPS on every `listen` address. **Trunk is a build tool only; you don't need to run `trunk serve`.** Build the browser bundle from the checkout:

```text
cargo install --locked trunk
rustup toolchain install nightly-2026-12-08 --profile minimal --target wasm32-unknown-unknown
rustup run nightly-2026-12-08 trunk build --release
```

The GPUI web dependency requires nightly; native builds still use Rust 1.100. Browser builds default to release mode in `Trunk.toml`. The native build precompresses the WASM download and serves it with standard HTTP gzip. Build the browser first, then rebuild `agent`: the HTML, JavaScript, WASM, icons, manifest, and service worker are embedded into that executable. `start.ps1` performs both builds in order on every run. For development, `web_dist = "dir"` in the config serves the bundle from that directory instead.

The web app prefers WebGPU when the browser can provide an adapter and otherwise starts with WebGL2. On phone-sized views, the hamburger button opens the chats as an overlay. The web layout follows the visible viewport, so the composer moves above the software keyboard and device safe areas. The app includes a standalone manifest, home-screen icons, and a service worker that caches only the app shell and public assets, never RPCs, chats, or keys. Use Safari's **Share → Add to Home Screen** to install it.

### Certificates

The certificate must cover the host in `url`, and remote devices need DNS for it. A public certificate for a name that points at private IPs works with DNS-01 validation. Restart the daemon after renewing it. Restrict access to the private key, and never send it to a client device. No client certificate is required; every request carries its paired device key instead.

With your own CA instead, for example [mkcert](https://github.com/FiloSottile/mkcert) on a VPN IP, each device must trust that CA. On iOS: transfer only `rootCA.pem` (from `mkcert -CAROOT`, never `rootCA-key.pem`), install the profile, and turn on full trust under **Settings → General → About → Certificate Trust Settings**. See [Apple's certificate trust instructions](https://support.apple.com/en-us/102390). Trust only a CA you control: it can sign certificates for other sites, too.

### Pair a browser

Run `agent pair` (or `.\target\release\agent.exe pair` on Windows after running `start.ps1`). It reads `data/config.toml`, picks the next free name (`browser`, `browser-2`, …), and prints a QR code and a link to the page served alongside `url`. Use `agent pair DATA` or `agent pair DATA NAME` to choose the directory or name. To write a native profile instead, use `agent pair --output client.toml`.

Open the printed link. It contains the WebSocket URL, device ID, and symmetric key in its fragment. The app imports the profile and removes the fragment from the address bar. After authenticating the daemon, it saves the profile in this browser's local website data, so reloads and new tabs reconnect without scanning again. Clearing website data or using another browser or origin requires pairing again. A web app added to the iPhone Home Screen keeps its own website data, separate from Safari: open it, paste the link into its **Pair this device** form, and tap **Connect**. The link is a secret, not a single-use invitation. Running `agent pair` again makes a new device without replacing an old one. Revoke a device with `agent revoke data NAME`; its saved key is then rejected.

## Remote clients and pairing

TLS encrypts every connection all the way to the daemon, and the client checks the daemon's certificate against the hostname in `url`. There is no plaintext listener.

Each pairing generates a random device ID and 256-bit key. Every request carries both inside TLS, and the daemon compares the key with its stored copy in constant time before acting, so only paired devices can make requests. Every paired device has full daemon access. Run `agent revoke data NAME` to reject that device's future requests. The local databases and model-provider traffic are not encrypted at this layer.

Each one-shot WebSocket connection carries one versioned MessagePack request and its reply, up to 8 MiB. Upgrade daemon and clients together (protocol v7). Workbench clients additionally open a persistent authenticated event stream on which the daemon pushes everything, so clients never poll: a change notification whenever daemon state changes (the client refreshes its overview and selected thread on that event, not on a timer), a snapshot of pending client queries whenever it (re)subscribes, and each new client query the moment it is created. Answers to queries travel back as their own authenticated requests, bound to the sending device and the query id. If the stream drops, the client reconnects with backoff and resynchronizes from the snapshot (already-answered questions are not reopened); runs continue while clients are disconnected. A few internal waits remain and none is client polling: the process tool blocks while a waiter thread reaps the child and the run's cancellation token kills the group if it is stopped or past its deadline, SQL queries carry a progress-handler deadline, reconnects back off, and the stream loop's short socket reads only notice disconnects between pushes.

The daemon allows up to eight concurrent runs, including multiple threads in the same project. Each thread can run only once at a time. Threads use the project folder unless a spawned thread has its own worktree. The process tool runs programs as the daemon's OS user. File-path checks and memory SQL restrictions do **not** constitute an OS sandbox.

## Querying clients

The agent has two tools for interacting with connected clients:

- `clients()` lists client IDs, paired device names, platforms, and advertised capabilities.
- `client_query(client_id, kind, question?, choices?)` uses `kind="state"` to read the selected project, thread, and view. `kind="ask"` displays a question to the user, with optional suggested answers and a field for writing a different answer.

Questions show their originating thread. The harness supplies that identity. Choosing a suggested answer submits it; a written answer is submitted with Answer; Dismiss reports a tool error. State replies are client data, while explicit answers are user input. The model receives the result through its normal tool-call history.

The daemon queues a typed `ClientRequest` for a connected client, pushes it on that client's event stream, and waits for its reply through the `Clients` interface, which `ConnectedClients` implements. Native and browser clients hold the authenticated stream open and dispatch pushed requests to the workbench. Replies are correlated with the query and authenticated device; another device cannot answer the query, and a second stream for the same device replaces the first.

State queries time out after 10 seconds; user questions after 10 minutes. Stop cancels outstanding queries immediately (the run's cancellation token wakes the wait). Clients remain responsive while a question is pending. Presence is the live stream itself: closing or suspending a client ends its session at once and fails its pending queries (denying any outstanding run approval) rather than expiring a poll lease. Queries and presence are transient. At most 16 queries may be pending per client.

## Read the code

Start with `protocol.rs`, then follow one request through:

1. `session.rs`: the `Agent` interface, the background client loop, and pushed-query tracking.
2. `wire.rs` and `wire/native.rs`: the profile, the request and reply encoding, and the WebSocket client.
3. `server.rs`: request handling and background runs. `server/setup.rs` holds the config, first-run setup, and pairing; `connected_clients.rs` implements client discovery and queued reverse queries.
4. `agent.rs`: the entire model/tool loop.
5. `model.rs`, `tools.rs`, and `store.rs`: the three concrete boundaries, behind the `ModelProvider` (with one `ApiFormat` per API), `MemoryStore`, and `AppState` interfaces. `catalog.rs` discovers models, and `store/sql.rs` holds the agent's own SQL tools.
6. `ui.rs`: the shared GPUI workbench's state. Its rendering is split by screen area into `ui/chrome.rs`, `ui/transcript.rs`, `ui/composer.rs`, and `ui/settings.rs`; `ui/web.rs` is the browser event loop.

The implementation is kept in a single crate, with unit tests at the end of their modules. Integration tests cover a full remote run, bidirectional client queries, and native Responses/Gemini tool continuations and usage accounting. No generated source is checked in. Most dependency volume comes from GPUI and gpui-component; dependencies themselves are outside the one-hour reading target.

```text
cargo fmt --check
cargo test --locked --no-default-features --features host
cargo check --locked --no-default-features --features ui
cargo clippy --locked --all-targets -- -D warnings
cargo +nightly-2026-12-08 check --locked --target wasm32-unknown-unknown --no-default-features --features web --bin agent-web
```

Tests use fake model responses and real local TLS WebSocket connections with a test certificate. They do not call paid APIs. CI defines Windows, macOS, and Linux checks; running that CI still requires hosting this folder as a repository.

To try the window without a daemon, keys, or model calls, run it against an in-process fake agent. Pass `running` to show a run in progress, `question` to show a question, or `approval` to show a command awaiting approval.

```text
cargo run --locked --example ui_preview
cargo run --locked --example ui_preview -- running
```

With the `snapshot` feature, `AGENT_UI_SNAPSHOT` saves the window's frame to a PNG and quits. It renders offscreen, so it also works over remote sessions without a visible desktop:

```text
AGENT_UI_SNAPSHOT=target/question.png cargo run --locked --features snapshot --example ui_preview -- question
```
