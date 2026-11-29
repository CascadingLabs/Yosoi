---
title: Surface
description: Read bounded web, image and video evidence through a JSON-lines session.
---

# Surface

`yosoi surface` keeps a reader alive while a coding agent sends one JSON command per line. Replies include the caller's optional `id`, an explicit success or error, and bounded evidence. Errors leave the session available for the next valid command.

## Read an immutable local Document

Use `document` to apply the same shared read protocol to a local Document file,
without opening a browser:

```sh
yosoi surface document --format xml --file catalog.xml --id catalog --source file:catalog
```

`--format` accepts `html`, `xml`, `json`, `text`, `rendered-dom` and
`accessibility-tree`. The last two require a positive `--epoch`. The command
prints a ready descriptor and then accepts JSON Lines requests on standard
input. `describe` returns the descriptor, observation and producer-issued root
reference. `read` accepts the same typed request used by Rust and Python:

```json
{"id":1,"op":"describe"}
{"id":2,"op":"read","request":{"operation":{"kind":"search","query":"lamp"},"budget":{"bytes":4096,"items":20}}}
```

Use references returned by these reads in later `inspect`, `expand` or `parent`
requests. Search is literal, and continuations remain bound to their original
operation and scope. `--max-bytes`, `--max-depth`, `--max-nodes` and
`--overview-depth` limit preparation; `--response-bytes` limits each complete
shared-read result independently. The outer JSON Lines reply budget remains
bounded as described below. On `document`, `web`, and `native-web`, use
`--context-tokens 4096` to place an additional ceiling on each evidence read.
For byte-based tokenizers, the CLI conservatively counts each serialized
UTF-8 byte as one token. Existing byte, item, and transport limits still
apply. Reserve space for prompts, history, and tool framing separately.
This local reader exposes no live actions. Use
`surface web` only when the owning browser binding is needed for live effects.

## Open a web surface

```sh
yosoi surface web --url https://cascadinglabs.com/yosoi/getting-started/what-is-yosoi/ --headless --archive ./surface-evidence --output ./surface-run
```

The web adapter uses ChromeDriver and regular sandboxed Chrome or Chromium. Set `CHROMEDRIVER` and `CHROME` to select installed executables. Each session starts an isolated profile.

Send commands on standard input:

```json
{"id":1,"op":"describe"}
{"id":2,"op":"read","request":{"operation":{"kind":"overview"},"budget":{"bytes":2048,"items":5}}}
{"id":3,"op":"attach"}
{"id":4,"op":"status"}
```

The initial cursor is detached. `attach` enables a live reader; `hot` acquires the action slot. Reading and focusing do not grant action authority. Captures are explicit: `refresh` publishes current evidence, and effects attempt a fresh capture before reporting their outcome. A live reader can inspect without clicking.

## Open a managed native Chrome session

Use `native-web` when the workflow needs the managed Session/Work provider and its page-scoped CDP network subscription. It launches regular Chrome or Chromium through Yosoi's browser Session, so it does not require ChromeDriver. `web` remains the isolated ChromeDriver provider and advertises DOM only.

```sh
yosoi surface native-web \
  --url https://qscrape.dev/eshop/html/product/obj-001/ \
  --headless --network-bodies --archive ./surface-evidence
```

`--network-bodies` opts the Surface policy into bounded body capture. Without it, response bodies are not exposed. A JSON `NetworkObservationPolicy` file can set independent queue, event, window, duration, body, URL-filter, method-filter and header-allowlist settings with `--network-policy path/to/network-policy.json`. The default URL view keeps the origin and removes path and query data. Header retention is empty, and authorization, proxy authorization, cookies and token headers are always excluded.

Arm network capture before the action that may issue requests. Event waiting is notification-driven and bounded; it does not poll or sleep for readiness.

```json
{"id":1,"op":"network_subscribe","retain_bodies":true}
{"id":2,"op":"network_wait","after_sequence":0,"timeout_ms":5000}
{"id":3,"op":"observe","representation":"network"}
{"id":4,"op":"read_view","representation":"network","request":{"operation":{"kind":"overview"},"budget":{"bytes":2048,"items":5}}}
```

`observe` freezes one `yosoi.network.v1` window with its session, tab, listener sequence, time interval, redirects, request state, gaps and coverage. A `NetworkPayloadRef` records whether a response body was retained, truncated, unavailable or unsupported. Copy its complete object into `network_payload` with an offset and byte limit to read base64 chunks; the decoded body becomes an HTML/JSON `Document` or a `FileDocument`. A gzip response is returned as browser-decoded bytes with the declared content encoding and SHA-256 provenance. It is not a wire capture.

The payload reference distinguishes the raw `Content-Type` header, CDP's effective MIME/charset, and the type detected from body bytes. `projection_basis` records whether Requests' declared-type rule, structured suffix, source sniffing, or typed file magic selected the representation. It also distinguishes CDP's UTF-8 normalized Unicode text view from its base64 transport form. A declared legacy charset remains in the raw header metadata and is not applied a second time to CDP text.

CDP response buffers use the shared Page-lifetime cap of 8 MiB per resource and 8 MiB aggregate for Requests and Surface consumers. Window retention separately records the selected body count, per-body and subscription byte limits. Bodies whose decoded `Network.dataReceived` size is unknown or exceeds the selected per-body cap are omitted before `Network.getResponseBody` is requested.

Cancel the subscription with `network_cancel`. The listener task and queues are released; bounded Network instrumentation stays enabled for the Page lifetime. The window always reports page-target scope and partial coverage. BiDi and the isolated `web` provider do not advertise this capability.

After close, restore a body saved by Archive without opening a browser with `yosoi surface payload --record ./surface-evidence/surface.yosoi --id ID --file ./response.bin`. Replace `ID` with the `NetworkPayloadRef.id` copied from the frozen window. The command verifies the outcome dependency and writes the exact retained Document or FileDocument bytes.

## Follow a reference before acting

Search with `read` and a search operation, then copy a returned shared reference into `focus_evidence`. The reply contains the cursor's native focus reference for action commands. Keep the two reference types distinct.

Before a click, the adapter checks that the current target still belongs to the captured document and is visible, enabled, and reachable by a hit test. A stale reference, detached cursor, or covered element is rejected. Each effect also revalidates the Rust action lease.

For the docs version story, search for `Documentation release`, focus its `summary` element, acquire `hot`, and click with a text expectation for `v0.1.0`. Search again after that capture, focus the `v0.1.0` link, and click with a text expectation for the archived page's version notice. Verify that the observed destination is the v0.1.0 archive route.

For a complete agent task on QScrape’s synthetic shop, follow [Surfaces](../concepts/surfaces.md).

An effect without an observed postcondition remains unconfirmed. A successful transport call alone does not establish that the requested task succeeded. Other web operations include fill, key, scroll, navigate, article inspection, screenshots, refresh, cool, and detach. A screenshot reply carries the shared `PixelArtifactInfo`; with archive policy enabled, its typed PNG pixels and provenance can be reopened through the normal Archive.

## Open a video surface

Install FFmpeg and FFprobe on PATH, or select their executable paths with `YOSOI_FFMPEG` and `YOSOI_FFPROBE`. Archive storage requires Unix.

```sh
yosoi surface video --file recording.mp4 --archive ./video-evidence --output ./video-run
```

Use describe and the shared read protocol to explore its lazy timeline. `seek` selects a time in microseconds; frame and crop commands materialize PNG artifacts and return their paths with measured timestamps and integrity metadata. Video advertises `controllable: false` and rejects action commands. The video reader retains recognized `VideoDocument` bytes. Ogg and MPEG-TS use bounded FFprobe validation because their signatures do not identify video on their own; detector MIME metadata remains unchanged.

## Open an image surface

The image reader accepts a local PNG or JPEG as a typed `ImageDocument`. It uses the same bounded `read` operations for region metadata, and separate pixel commands return encoded artifacts. Image search is unsupported because no OCR runs.

The `surface image` subcommand is available in this source revision; the 0.4.0 release binary does not include it yet.

```sh
yosoi surface image \
  --file dashboard.png \
  --output ./image-run \
  --archive ./image-evidence
```

To explore an archived root PixelArtifact after removing the original file or video decoder input, pass its typed reference JSON and the existing Archive root:

```sh
yosoi surface image \
  --pixel-artifact-ref '{"document":"document:v1:reference-uuid"}' \
  --archive ./image-evidence \
  --output ./frame-run
```

The referenced artifact must be a root source raster. Derived artifacts retain their original coordinate map and cannot be silently made a new crop root.

`describe` reports overview, expand, inspect, parent, direct, overview-image, resize, and crop capabilities. The source read is capped at 8 MiB by default. Decoding is capped at 8,192 pixels per side and 64 MiB of allocation. Returned artifacts default to 16,777,216 pixels and 8 MiB, with up to 32 retained artifacts. Override `--max-source-bytes`, `--max-side`, `--max-decoded-bytes`, `--max-output-pixels`, `--max-output-bytes`, and `--max-retained-artifacts` within their supported limits.

Send the shared structural read, then choose how many pixels to receive:

```json
{"id":1,"op":"read","request":{"operation":{"kind":"overview"},"budget":{"bytes":2048,"items":5}}}
{"id":2,"op":"image_direct"}
{"id":3,"op":"overview_image","max_side":640}
{"id":4,"op":"crop_image","rect":{"x":960,"y":540,"width":320,"height":180}}
{"id":5,"op":"resize_image","width":640,"height":360}
```

`image_direct` returns the exact original encoded raster. `overview_image` and `resize_image` apply the named triangle resampling operation. `crop_image` uses explicit coordinates in the original raster. Each pixel reply includes artifact identity, digest, dimensions, parent, operation parameters, and the exact coordinate transform. The output directory receives the image bytes. With `--archive`, the source and each returned artifact use the existing typed media payload store, and replies include references that Rust or Python can reopen. Normal close also exports `surface.yosoi` with the source, pixel provenance and read receipts. The portable file can be opened through Archive or `--pixel-artifact-ref`; it does not run browser or video replay.

## Replay or run again

Archive policy is enabled by `--archive`. Web and video sessions checkpoint immutable evidence and update `record.json`; image sessions save typed pixel artifacts as they are produced. Normal close exports `surface.yosoi`, a self-contained portable file. Move that file to another directory or machine without keeping the original Archive. Close the session to seal it before using a confirmed action recipe for a live repeat.

```sh
yosoi surface replay --record ./surface-run/surface.yosoi --repeat 3
yosoi surface repeat --record ./surface-run/surface.yosoi --count 3 --headless --output ./surface-repeat
yosoi surface replay --record ./video-run/surface.yosoi --repeat 3 --output ./saved-pixels
yosoi surface export --record ./surface-run/record.json --file ./portable-copy.yosoi
```

Browser archiving with `web` and `native-web` syncs new evidence in a
journal. Use a fresh output directory. Keep `surface-journal.log` alongside
`record.json` for live reads and recovery after an interruption. Normal close
replaces the live handle and exports the standard `surface.yosoi` file.

Replay reads saved evidence without opening a browser. Saved video frames replay without a decoder. Repeat performs new effects in a fresh browser session on each iteration, resolving targets against new evidence. It requires a sealed confirmed recipe with explicit targets and postconditions; it does not reuse old references as action permits. Existing `record.json` handles remain readable while their original directory exists. `export` can package those older runs into a portable file. Export destinations must not exist.

Incomplete portable outcomes remain inspectable through the SDK, but CLI replay rejects them rather than claiming a complete reconstruction. Portable files preserve rejected and unknown operation receipts. See [Archiving a surface](../concepts/archiving-a-surface.md) for Rust and Python save/reload examples and retention limits.

Archive storage is opt-in. A recording failure prevents further effects rather than silently discarding their evidence. EOF, close, Ctrl-C, and SIGTERM release the browser session. Replies default to 4,096 bytes, support 1,024 through 16,384 bytes, and reject oversized input lines above 64 KiB.

Use `yosoi surface --help` for command options. Continue with [Surfaces](../concepts/surfaces.md) for document, image and video walkthroughs, or [Archiving a surface](../concepts/archiving-a-surface.md) for portable outcomes.
