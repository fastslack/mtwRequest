# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `mtw-mesh`, a separate program that connects two instances without telling
  either one where the other is. All traffic goes through a relay, sealed end
  to end: the relay sees addresses and who talks to whom, never what is said.
  The list of messages is closed, there is one key per relationship, and a
  stranger gets no answer. Nothing uses it yet, and it is not part of the
  release archives.
- `mtw-mesh-relay`, the relay for it. It lets in only the ids it is given and
  writes nothing down.

## [0.7.0] - 2026-12-26

### Performance

Measured against 0.6.1 on an Apple Silicon Mac; the last two in a Linux
container. A single request takes the same time as before (0.05 ms).

| | 0.6.1 | 0.7.0 |
|---|---|---|
| 8 `llm.complete` calls of 1 s sent together | 8 s | 1 s |
| Ping from another client during 400 heavy queries | 5.9 s | under 1 ms |
| Memory after 300 MB published to a client that never reads | 392 MB | 107 MB |
| Delivery with a 24 ms round trip, p99 | 87 ms | 26 ms |
| CPU with no file descriptors left | 101 % | about 0 |

### Added

- `llm.complete` takes `cache_system: true` to mark the system prompt for
  the provider's prompt cache: on the Anthropic wire the system goes out as
  a block with `cache_control: {type: "ephemeral"}`, so the same long system
  sent again within 5 minutes is read back at a tenth of the input price.
  OpenAI-compatible endpoints cache on their own and ignore it. Callers that
  leave it out get the request they got before.

### Changed

- Calls on one bridge connection run side by side (up to 256) instead of one
  at a time. A caller that keeps a single socket, as Kernl does, had every
  `llm.complete` wait for the ones before it. Calls that answer without
  waiting still run in the order they arrive. Answers may come back in a
  different order from the requests: match them by `id`.
- A WebSocket client with more than 64 MiB waiting to be sent to it is
  disconnected. Its queue used to grow until the broker ran out of memory.
  `WebSocketTransport::with_send_queue_limit` sets another limit.
- A WebSocket client that gives no sign of life for three `ping_interval`s is
  disconnected. Anything it sends counts, and so does taking data that was
  waiting for it, so a slow download is not cut. `ping_interval = 0` turns
  pings and this check off.
- `max_message_size` and `max_connections` are enforced. They were read and
  ignored: a client could send up to 16 MiB in one frame, and connections had
  no limit. A larger message closes its connection, and a connection past the
  limit gets a 503. A `max_message_size` that cannot be read stops the start.
- One connection may run 32 requests at once
  (`MTW_MAX_INFLIGHT_PER_CONNECTION`) and have 1024 in line; past that it gets
  a 429. The 256 shared slots stay (`MTW_MAX_INFLIGHT_REQUESTS`).
- `mtw_bridge::from_config` no longer fails when the other side is not up: the
  bridge connects on the next call.

### Fixed

- `serde_json` 1.0.157: a message with deeply nested JSON could overflow the
  stack and stop the broker (RUSTSEC-2026-0650).
- A bridge tool that panics after it starts waiting answers its call with an
  error instead of closing the connection.
- Requests over the limit no longer stop the event loop. While they waited for
  a slot, no other client got an answer, not even to a ping.
- The bridge to the kernel connects again after the kernel restarts, or when
  it starts after the broker. It used to stay closed until the broker
  restarted.
- Out of file descriptors on Linux, the broker no longer takes a whole core and
  fills the log: it waits between attempts to accept.
- WebSocket connections set `TCP_NODELAY`. Without it a message could wait a
  network round trip for the one before it to be acknowledged.
- `mtw new` writes a `max_message_size` the server can read.
- A connection that never finishes its WebSocket upgrade is closed after 10
  seconds.
- A closed bridge connection is released. It used to stay half open, still
  subscribed to events, until the next event was sent.
- The Docker image builds again from a clean checkout. The builder was still
  on `rust:1.88` while the workspace needs 1.94, it now stays on bookworm like
  the runtime stage (a trixie-built binary asked for `GLIBC_2.38`), and the
  default config comes from `mtw.toml.example`, since `mtw.toml` is gitignored.

## [0.6.1] - 2026-11-21

### Added

- `llm.complete` bridge tool and `mtw_ai::gateway`: one LLM call to one
  provider endpoint (OpenAI-compatible or Anthropic) for a caller that keeps
  its own routing, retries and accounting. Endpoint, key and model come with
  every call and are never stored. The outcome is data: text, model and every
  token count (cache reads and writes included), or the failure kind (HTTP
  status with body and rate-limit headers, timeout, network, invalid
  response). Cloud calls go through the broker's egress profile; local
  endpoints skip it.

## [0.6.0] - 2026-11-21

### Added

- Users on the broker. The broker tells the kernel it can hold users to
  their permissions (`X-Mtw-Broker-Features: principals`); a kernel that
  answers `200 {"kind":"user","id":"…"}` admits that user with role `user`.
  A user may only subscribe to `changes` and `user:<id>`, and publish RPC
  requests on `rpc`. Anything else gets a 403 error frame.
- Every RPC request on `rpc` carries `metadata.principal` and
  `metadata.reply_to`, written by the broker over whatever the client sent.
  A response from the owner that names `reply_to` goes to that connection
  only.
- `broker.info` request action: the broker's version and features.

## [0.5.1] - 2026-11-21

### Fixed

- The broker hung on the first handshake after a cached token expired, and
  then on every later handshake. The broker auth cache held DashMap's `get`
  guard across `remove` on the same shard. Every 0.5.0 deployment with auth
  enabled is affected after `MTW_AUTH_CACHE_SECS` (10 s by default), so
  upgrade from 0.5.0.

## [0.5.0] - 2026-11-21

### Breaking

- The WebSocket broker now authenticates every handshake. A client must send
  a token, either as `?token=` or as `Authorization: Bearer`. The broker
  checks it against the kernel's `GET /api/auth/broker`, where only the super
  admin passes:
  - 401 for a missing or invalid token
  - 403 for a user token
  - 503 when the kernel is down or `MTW_AUTH_KERNEL_URL` is unset

  Verdicts are cached for `MTW_AUTH_CACHE_SECS` (default 10).
  `MTW_AUTH_DISABLED=true` opens the broker, for isolated dev setups only.
- Minimum supported Rust version is now 1.94.

### Changed

- `mtw-server` runs each `Request` message in its own task instead of on the
  main event loop. At most 256 run at once (`MTW_MAX_INFLIGHT_REQUESTS`).
  Responses to requests from one connection can now arrive out of order;
  clients match them by `ref_id`. Under load with 32 connections and a 5 ms
  kernel tool, throughput went from 180 to about 4,500 req/s.
- The kernel bridge multiplexes calls over its socket. Many calls can be in
  flight at once instead of one at a time behind a mutex.
- Rust dependencies moved to their latest major versions, the Go WhatsApp
  bridge's dependencies were updated, and so were the TypeScript client's dev
  dependencies.

### Fixed

- A bridge response that arrived after its call timed out was read as the
  answer to the next call, leaving every later call one response behind. Late
  responses are now dropped.
- Event frames that the kernel pushes on the bridge socket no longer break the
  next call.
- When the bridge socket closes, waiting calls fail at once instead of waiting
  for the timeout.

## [0.4.0] - 2026-05-04

### Added

#### `mtw-net` crate — central outbound networking
- New `crates/mtw-net` factory builds every `reqwest::Client` from a
  single, profile-driven config so a single `[net].default_profile`
  flag can route every outbound HTTP call (AI providers, exchange,
  integrations, registry, torrent webseeds, federation HTTP) through
  a VPN/Tor SOCKS5.
- Profiles in this release: `Direct`, `Proxy` (HTTP, HTTPS, SOCKS5,
  SOCKS5h). Reserved (gated behind cargo features, not built):
  `Wireguard` via `boringtun`, `Tor` via `arti`.
- HTTPS-only mode, configurable TLS minimum-version floor (1.2 or
  1.3), shared user-agent, optional proxy bypass list.
- `NetFactory` caches one client per profile name (cheap clone).
- Process-wide `OnceLock`-backed global so call sites can opt in with
  a one-line change (`mtw_net::default_client()` /
  `default_client_builder()`); falls back to a stock `reqwest::Client`
  when no factory is installed (zero-impact on callers that don't care).
- `NetConfig::from_mtw_toml` parses `[net]` out of the same `mtw.toml`
  used by `MtwConfig` without coupling `mtw-core` to `mtw-net`.

#### Outbound traffic now honours `[net]` everywhere
- Every cloud-facing `reqwest::Client` is now built via mtw-net:
  `mtw-ai` cloud providers (Anthropic, OpenAI), `mtw-exchange/bitvavo`,
  `mtw-integrations` (cloud AI providers + OAuth2), `mtw-registry`,
  `mtw-federation` HTTP fallback, `mtw-http`'s `MtwHttpClient`.
- `mtw-server` reads `[net]` at boot and installs the factory before
  any provider is constructed.
- Local providers (`mtw-ai/ollama`, `mtw-ai/lmstudio` and their
  `mtw-integrations` counterparts) deliberately bypass the profile —
  routing localhost requests through a SOCKS5/Tor proxy would break
  them and offers no privacy upside.

#### `mtw-torrent` crate + `torrent.*` bridge tools
- New `crates/mtw-torrent` exposes `torrent.add`, `list`, `get`,
  `remove`, `pause`, `resume`, `health`, `encryption.profiles`,
  `encryption.set_default` over the bridge for mtwKernel.
- `librqbit` 8.x backend behind cargo feature `librqbit-engine`; an
  in-memory `MockEngine` is the default fallback so the crate
  compiles without librqbit's heavy deps.
- **Async `add`** semantics: `librqbit::Session::add_torrent` for a
  magnet awaits `resolve_magnet` for ~30 s+ on poorly-seeded
  torrents — too long for the bridge. `add()` returns a synthetic
  detail (`status: metadata`) immediately and resolves the magnet in
  a background task. Side-map sidecar persists the user-supplied
  fields (encryption profile, category, tags, description, ext)
  that librqbit doesn't track, surviving the handle's lifetime.
- Single shared 2 s-tick **progress pump** emits
  `torrent.metadata_ready` (one-shot when files resolve),
  `torrent.progress` (active states only), `torrent.done` (one-shot
  at finished), and `torrent.error` through the bridge event bus.
- Embedded HTTP **data plane** is librqbit's own `HttpApi` with
  native HTTP `Range` support, bound to `TORRENT_HTTP_LISTEN`
  (default `127.0.0.1:9999`). `stream_url(infohash, file_idx)`
  returns `http://<listen>/torrents/{ih}/stream/{idx}` for the
  kernel proxy.
- Server bin opt-in via `cargo build -p mtw-server --features
  torrent`. Env vars: `TORRENT_ENABLED`, `TORRENT_STORAGE_PATH`,
  `TORRENT_HTTP_LISTEN`, `TORRENT_DEFAULT_PROFILE`,
  `TORRENT_PROFILES_FILE`, `TORRENT_STORAGE_QUOTA_BYTES`.

#### `mtw-bridge` — server-pushed events
- `BridgeEventBus` lets any tool handler push frames to every
  connected client through the same Unix socket as responses,
  distinguished by a `type: "event"` field instead of `id`.
  Backwards compatible: clients that only know about responses can
  ignore unknown frames.
- Per-connection writer is mpsc-fed so events and responses don't
  interleave mid-frame. Capacity 256 / subscriber; slow consumers
  see `Lagged` and skip ahead — emitters never block.
- Bridge socket auto-`chmod 0666` after bind so non-root clients
  (e.g. mtwKernel container as uid 1000) connect without manual
  chmod. Override with `MTW_BRIDGE_SOCKET_MODE` (e.g. `0660` for
  hardened deployments with shared gid).

### Changed
- Workspace `serde` gains the `rc` feature flag — required by
  librqbit 8.1.1's HTTP API, harmless elsewhere.
- `Dockerfile` exposes port 9999 (torrent data plane); container
  defaults bind on `0.0.0.0:9999` and store data at
  `/var/lib/mtwrequest/torrents`.
- `docker-compose.yml` adds named volume `mtw-torrent-data` so
  downloads + librqbit `_meta/state.json` (resume data) survive
  `docker compose up -d --build`. Sets
  `MTW_BRIDGE_SOCKET_MODE=0666` so the kernel container connects
  without per-restart manual chmod.

### Fixed
- `Payload` wire format pinned back to PascalCase (`"None"`,
  `"Text"`, `"Json"`, `"Binary"`) so existing TS clients
  (`@matware/mtw-request-ts-client` v0.1.x — kernel + dashboard)
  keep decoding frames. Lowercase variants kept as `serde(alias)`
  for forward-compat.

## [0.3.0] - 2026-04-24

### Added

#### Performance · fanout hot path (6.5× faster vs 0.2.0 baseline)
- `SharedEnvelope` in `mtw-protocol` caches all wire forms (JSON text,
  MTW binary, MsgPack) lazily so a fan-out to N subscribers serializes
  the message exactly once regardless of subscriber count.
- `ConnTarget` trait + `EnvelopeSink::resolve()` resolve each
  subscriber's writer handle once at subscribe time, so every
  broadcast skips the conn-id → sender lookup entirely.
- `ArcSwap<Vec<SubscriberEntry>>` subscriber snapshot in
  `mtw-router`: publish reads the sub list via a single atomic load
  with zero DashMap shard locks.
- Per-connection writer task batches WebSocket frames with
  `SinkExt::feed` then one `flush()` per burst, collapsing many TCP
  syscalls into one.
- `tokio-tungstenite` upgraded to 0.29 — the cached JSON bytes are
  now wrapped into `Utf8Bytes` via `from_bytes_unchecked`, making the
  text delivery path fully zero-copy.
- `bench-mtw-server` ships with `tikv-jemallocator` as the global
  allocator: p99 latency variance under burst patterns collapsed from
  ~6× spread to ~7 % spread.

Fanout 500 subs p50 dropped from **418.9 ms → 52.5 ms**. Under jemalloc
the p99 sits at **85 ms**, ahead of NATS (91 ms) and Centrifugo
(251 ms).

#### MsgPack wire format (opt-in)
- New subprotocol `mtw.msgpack.v1` negotiated via
  `Sec-WebSocket-Protocol` at handshake.
- `SharedEnvelope::msgpack()` caches an `rmp-serde`-encoded body
  alongside the JSON and MTW binary forms.
- `WsConnTarget::format` captures the wire choice once at subscribe
  time (JsonText / MtwBinary / MsgPack) so the broadcast hot path
  doesn't branch on a DashMap lookup.
- Bench-client honours `MTW_WIRE=msgpack` to opt in from the runner.

Measured over 10 alternating JSON/MsgPack runs (fanout 500 subs):
- p50 median: **54.14 ms → 44.65 ms** (−17.5 %)
- p99 median: 86.97 ms → 79.30 ms (−8.8 %)
- **p99 IQR: 24.45 ms → 5.17 ms** (4.7× tighter tail distribution)

#### bench-suite/
- Reproducible Rust workspace that benchmarks mtwRequest against
  NATS, Centrifugo, and Socket.IO under identical Docker caps
  (2 CPU / 2 GB). Includes fanout (50 / 500 subs), echo RTT, and
  connect-storm scenarios. HdrHistogram output, markdown summaries,
  optional matplotlib plots.
- `./bench` one-shot runner, `./bench check` health probe.

#### bench-suite/site/
- Static single-page report (index.html + style.css + script.js +
  ApexCharts via CDN) showcasing the benchmark matrix with
  interactive charts, optimization journey, wire-format section, and
  methodology. No build step, no server.

### Changed
- `MtwTransport` trait gains `send_envelope()` for the hot fan-out
  path; the default impl falls back to `send()` for non-WS
  transports.
- `ConnTarget::deliver()` and `EnvelopeSink::deliver()` now take
  `&Arc<SharedEnvelope>` by reference to avoid a per-subscriber
  `Arc::clone`.

### Fixed
- `mtw-whatsapp` accepts `"attachments": null` from the Go bridge
  (previously rejected deserialisation).

## [0.1.0] - 2026-03-26

### Added

#### Core
- Module system with `MtwModule` trait, lifecycle hooks, and module registry
- Server with builder pattern and TOML configuration (`mtw.toml`)
- Wire protocol with ULID message IDs, typed payloads, and binary frame format
- Environment variable expansion in config files

#### Transport
- WebSocket transport using tokio-tungstenite
- Auto ping/pong keep-alive
- Connection lifecycle management

#### Routing
- Channel-based pub/sub with glob pattern matching (`chat.*`)
- Middleware chain with priority ordering
- Message history per channel
- Channel member limits and presence tracking

#### AI
- `MtwAIProvider` trait with streaming support
- `MtwAgent` trait with tool calling
- Multi-agent orchestrator (ChannelBased, Pipeline, FanOut, RoundRobin)
- Agent memory and context management
- Built-in providers: Anthropic (Claude), OpenAI (GPT), Ollama (local)

#### Authentication
- JWT authentication with token creation, validation, and refresh
- API key authentication with generation and revocation
- Auth middleware for message pipeline
- OAuth2 client with 12 pre-configured providers

#### HTTP Client
- `MtwHttpClient` with response pipeline architecture
- 16 built-in pipeline stages:
  - StatusCheck, JsonParse, Retry, AuthRefresh
  - Cache (ETag/Last-Modified), RateLimit, Pagination
  - Timeout, Transform, Validate, HeaderExtraction
  - Logging, CircuitBreaker, Metrics, Decompression, StreamProcessing
- Auto-pagination iterator
- Configurable auth strategies (Bearer, Basic, ApiKey, OAuth2)

#### Integrations
- 20 API integrations: GitHub, GitLab, Slack, Discord, Telegram, Twilio, SendGrid, Stripe, PayPal, AWS S3, Google Cloud Storage, Firebase, Supabase, Notion, Airtable, Jira, Linear, Vercel, Cloudflare, Docker Hub
- 10 AI model providers: Anthropic, OpenAI, Google Gemini, Mistral, Cohere, Meta Llama, xAI Grok, DeepSeek, Ollama, HuggingFace
- RSS/Atom feed reader

#### Ecosystem
- Module manifest format (`mtw-module.toml`)
- Dependency resolver with topological sort and semver matching
- Marketplace registry client
- SDK with builder API and prelude for module developers
- Test harness with mock transport, mock client, and assertion macros

#### Frontend SDKs
- `@mtw/client` — Universal WebSocket client with auto-reconnect
- `@mtw/react` — MtwProvider, useChannel, useAgent, useStream hooks
- `@mtw/svelte` — Reactive stores for connection, channels, agents
- `@mtw/vue` — Composables: useMtw, useChannel, useAgent
- `@mtw/three` — Three.js scene sync and asset streaming

#### Language Bindings
- Node.js binding design (NAPI-RS)
- Python binding design (PyO3)
- PHP binding design (C FFI)
- WASM binding design (wasm-bindgen)
