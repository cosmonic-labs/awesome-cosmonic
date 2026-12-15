# file-trigger

> **Experimental.** A file trigger for wasmCloud and Cosmonic: a sandboxed host
> component plugin that calls a workload when a file lands in a folder the
> workload was granted. It polls on a timer, because WASI gives components no
> file-change notifications.

## How it works

Desktop host plugins get no filesystem ("no environment, no filesystem
preopen"), so the plugin never touches a folder. The **workload lends its own
folder grant** through a small interface it exports:

```
plugin (timer, settle, hashing, dedupe, retries)        workload (owns the folder grant)
  every poll-interval ── source.list(watch, dir) ───────▶ lists /inbox
  once settled ────────── source.read(watch, path, off) ─▶ 64 KiB chunks, for the SHA-256
  new content ─────────── handler.on-file(event) ───────▶ does the work
  first poll / after ──── source.load-state / save-state ▶ keeps .watch-state-<watch>
```

The plugin keeps the policy: settle, hashing, dedupe by content, one event per
file at a time, retries with doubling backoff, the `missed` count. The workload
keeps the data: the files and a small record of handled hashes, so a restart
skips what was already handled.

## WIT: `cosmonic:watch@0.1.0`

| Interface | Who exports it | What |
| --- | --- | --- |
| `types` | plugin | `file-event` (`id` = content hash, `watch`, relative `path`, `size`, `attempt`, `missed`), `handler-error` (`retry`, `failed`, `other`), `watch-error` |
| `handler` | workload | `on-file(event)`; the delivery rules are in its doc comment |
| `source` | workload | `list`, `read`, `load-state`, `save-state` over the workload's own grant |
| `watcher` | plugin | `register`, `unregister`, `list` for watches added at run time |

Worlds: `handler-only`, `client` (adds `watcher`), `workload` (`handler` +
`source`, the one users build against) and `host-plugin`.

## Binding config (closed: an unknown key fails the deploy)

| Key | Default | Meaning |
| --- | --- | --- |
| `watch.<name>` | — | A folder relative to the workload's grant (`.` is the grant itself) |
| `pattern.<name>` | `*` | File-name globs, comma-separated (`*.pdf,*.jpg`); case-insensitive |
| `poll-interval` | `2s` | How often each folder is listed (minimum `100ms`) |
| `settle` | `2s` | Size and modification time unchanged this long before delivery |
| `max-file-size` | 64 MiB | Larger files are never delivered |
| `startup-scan` | `true` | Deliver files already present at bind time (handled ones are skipped) |
| `max-registrations` | 8 | Run-time watches per workload |
| `retry.max-attempts` | 5 | Deliveries including the first |
| `retry.backoff` | `1s` | First retry delay; doubles each time |

## Run the example on Cosmonic Desktop

`examples/drop-notify` is the smallest complete workload: an upload page, an
`/inbox` folder grant, and a card (plus a browser notification) for every file
the trigger delivers. Its own README has the steps; in short:

1. Install the plugin: build it (`cargo build --release --target wasm32-wasip2`),
   then add a `file-trigger` entry to Desktop's `plugins.yaml` (Settings →
   Component plugins → Add plugin, or `PUT /v1/plugins`) with
   `file: <abs path>/file_trigger.wasm` and `allow_unsigned: true`, and restart
   the daemon. `GET /v1/plugins` shows `file-trigger loaded`.
2. Build and push `examples/drop-notify`, fill `__IMAGE__` and `__INBOX_DIR__`
   in its `deploy/workload.yaml`, apply it.
3. Open http://drop-notify.localhost:8200 and upload a file, or drop one into
   the inbox folder.

`scripts/acceptance.sh` does all of that and checks the guarantees below.

## Guarantees (each checked by `scripts/acceptance.sh`)

- A file dropped in the folder is delivered **once, after `settle`** (a PDF,
  about 4 s after the write with the defaults).
- A file **still being written is not delivered early**: a file appended to
  once a second for 5 s is delivered once, at its final size.
- After a **restart with `startup-scan`**, files that arrived while the workload
  was down are delivered, and files already handled are skipped.
- The same content under another name is not delivered twice; the event `id`
  is the content's SHA-256 (it matches `shasum -a 256`).
- An **unknown binding key** is refused; the workload does not start.
- Paths in events are relative to the granted folder, never host paths. Names
  that start with `.` are never delivered, and a listing name containing `/`,
  `\` or `..` from the workload is dropped.
- Watches are isolated by workload identity; unbinding forgets everything the
  plugin held for that workload.
- The project builds and tests from a clean checkout.

## Build and test

```sh
cargo test                                          # 58 unit tests (spec, engine, registry, state, fsio)
cargo build --release --target wasm32-wasip2        # the plugin component
cargo clippy --release --target wasm32-wasip2 --all-targets
DROP_INBOX=<inbox dir> cargo test --test e2e -- --ignored   # needs drop-notify deployed
scripts/acceptance.sh                            # the whole acceptance check on Desktop
```

## Tested versions

- Cosmonic Desktop 0.5.34 (macOS), wasmCloud host plugins as Desktop loads them.
- Rust 1.97.1, `wasm32-wasip2`; wit-bindgen 0.60.

## Limits of this implementation

- **Polling, not notifications.** Delivery lags a file's arrival by up to
  `settle` plus one `poll-interval`. A folder with very many files is listed in
  full every poll (capped at 10,000 entries).
- **At-least-once.** The handled-hash record is saved once per poll after a
  success, so a restart within one `poll-interval` of a delivery can deliver
  that file again. Handlers should be idempotent on the event `id`.
- **The record is the workload's to keep.** If the workload loses
  `.watch-state-<watch>`, `startup-scan` delivers every file present again. The
  plugin keeps the newest 10,000 hashes.
- **An unknown key leaves the workload "starting".** Desktop retries the start
  and shows the plugin's refusal as the last error; the workload never runs.
- **Not recursive.** A watch covers one folder; subfolders are ignored.
- **The plugin is unsigned** in local installs (`allow_unsigned: true`). The
  intended release path is a signed image on GHCR (see below); until then
  strict signing policies will refuse it.
- **No release yet.** CI (`.github/workflows/file-trigger.yml` at the
  repository root) checks formatting, runs the native tests and Clippy, and
  builds the plugin, the test workload and the `drop-notify` example. It does
  not publish an image yet.

## License

Apache-2.0, see `LICENSE`.
