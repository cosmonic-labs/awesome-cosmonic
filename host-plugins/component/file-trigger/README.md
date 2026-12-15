# file-trigger

A [host component plugin](https://wasmcloud.com/docs/runtime/creating-host-component-plugins/)
that implements [`cosmonic:file-trigger@0.1.0`](../../../wit/cosmonic-file-trigger/).
It calls a workload's `handler` export when a file in a folder the workload's
binding declares is created, modified or deleted, and serves `reader` so the
workload can read those files.

It is written in Rust on `wasi:filesystem@0.3.0`. The folders come from
host-path volumes mounted into the plugin, and calls go through
`wasmcloud:host/workload-call`.

## Using it from a workload

Implement `cosmonic:file-trigger/watched` to be told about changes, or
`watched-reader` to read the files as well:

```wit
world my-workload {
    include cosmonic:file-trigger/watched-reader@0.1.0;
}
```

```rust
impl handler::Guest for Component {
    async fn on_change(event: FileEvent) -> Result<(), HandlerError> {
        match event.change {
            Change::Created(_) | Change::Modified(_) => {
                let retry = |err: ReadError| HandlerError::Retry(Some(format!("{err:?}")));
                let (bytes, done) = reader::read(event.watch, event.path, 0)
                    .await
                    .map_err(retry)?;
                let bytes = bytes.collect().await;
                // The stream ending alone does not mean every byte arrived.
                done.await.map_err(retry)?;
                // ...
            }
            Change::Deleted => {}
        }
        Ok(())
    }

    async fn on_resync(event: ResyncEvent) -> Result<(), HandlerError> {
        // Events alone no longer describe the folder: list it and reconcile.
        let listing = reader::list(event.watch)
            .await
            .map_err(|err| HandlerError::Retry(Some(format!("{err:?}"))))?;
        // ...
        Ok(())
    }
}
```

Grant the interfaces and declare the watches in the workload's binding:

```yaml
host_interfaces:
  - namespace: cosmonic
    package: file-trigger
    version: "0.1.0"
    interfaces: [handler, reader]
    config:
      watch.orders: /data/orders
      include.orders: "*.csv"
      watch.uploads: /data/uploads
      recursive.uploads: "true"
      settle: 2s
```

### Binding configuration

Every watch is named, and its keys end in that name. A watch's folder must be
an absolute path inside one of the plugin's volume mounts.

| Key | Default | Meaning |
| --- | --- | --- |
| `watch.<name>` | required | The folder to watch. |
| `include.<name>` | `*` | Comma-separated file name patterns to deliver. `*` and `?` match within a name. |
| `exclude.<name>` | `.*,*~,*.tmp,*.swp,*.part` | File name patterns to skip. With `recursive`, folder names that match are skipped too. An empty value excludes nothing. |
| `recursive.<name>` | `false` | Watch subfolders too. Paths are then relative paths such as `2026/12/a.csv`. |
| `poll-interval` | `1s` | How often each folder is listed, from 100ms to 1h. |
| `settle` | `1s` | How long a file must stay unchanged before it is delivered, up to 1h. |
| `initial` | `none` | `existing` also delivers files present when the watch starts, as `created`. |
| `max-entries` | `10000` | Most files listed per watch. A folder over the limit raises an `overflow` resync. |
| `max-in-flight` | `8` | Most events in flight to the workload at once. |
| `retry.max-attempts` | `3` | Most deliveries of one event, counting the first. |
| `retry.backoff` | `1s` | Wait before the second attempt, doubled for each attempt after it. |
| `handler-timeout` | `1m` | How long one handler call may run before it is cancelled and counted as `retry`, from 100ms to 1h. |

The plugin refuses to bind a workload whose binding has an unknown key, an
invalid value, a key given twice, a watch without `handler` granted, or a
folder outside its mounts. `reader` works only if it is listed in
`interfaces`. A rebind keeps watches whose configuration did not change. A
watch that changed starts again, with a `started` resync.

### What the plugin guarantees

- **State, not operations.** Each scan is compared with what the workload has
  already been told. A file created and then changed is one `created`, a file
  created and removed between scans is nothing, and a rename is a `deleted` and
  a `created`.
- **Settled.** A file is delivered once it has stayed the same size and
  timestamps for `settle`, so a handler does not see a file half-written.
- **One event per path at a time.** A path's next event waits until its
  handler returns, and then reflects the newest state. Paths are delivered in
  parallel, up to `max-in-flight`. When calls are limited, watches and then
  paths take turns, so a busy watch cannot keep the others waiting.
- **Resync first.** Every watch begins with a `started` resync and holds its
  changes until the workload answers it. A watch also raises `overflow` when
  it has more files than `max-entries`.
- **Retry.** `retry` redelivers the same event, with the same `id` and a
  higher `attempt`, after a doubling backoff. `failed`, `other` and an
  exhausted retry count the event as delivered. A change during a retry wait
  replaces the event with a new one.
- **Time limit.** A call still running after `handler-timeout` is cancelled
  and counted as `retry`, so a handler that hangs cannot hold its path, its
  watch's `started` resync, or a slot of `max-in-flight` for good.
- **Unreadable entries stay put.** A subfolder or file the plugin cannot read
  is logged once, and nothing in it is delivered or taken for deleted until
  it can be read. The rest of the watch carries on, and `reader.list` reports
  the listing as incomplete meanwhile. Only a watch folder that cannot be read
  at all stops the watch.
- **Nothing lost while unreachable.** If the workload cannot be called, its
  events wait. They are delivered when it can be called again.
- **Scoped reads.** `reader` answers only for the caller's own watches, and
  only for paths the watch would deliver. It refuses absolute paths, `.` and
  `..`, excluded folders, subfolders of a watch that is not recursive, and
  paths through a symbolic link.

### Limits of this implementation

- It polls. Changes are seen within `poll-interval`, and a change that is
  undone before the next scan is not seen. A change that keeps a file's size
  and timestamps the same is not seen either.
- State is held in memory. A restarted plugin begins every watch with a
  `started` resync. Changes made while it was stopped are not delivered as
  events, so the workload should list the folder.
- Symbolic links are skipped, both as files and as folders.
- A host does not let a workload mount a folder that a plugin mounts, so the
  workload reads the files through `reader` and cannot write them.

## Published component

CI publishes the plugin to `ghcr.io/cosmonic-labs/host-plugins/file-trigger`
after the build and host integration tests pass on `main`. `latest` follows
`main`; `sha-<first 12 commit characters>` identifies a build. A manual run of
the `file-trigger` workflow on `main` also publishes. Older workflow reruns
publish their commit tag but leave `latest` unchanged if the plugin,
file-trigger WIT, registry configuration, or workflow differs from current
`main`. Pull requests and runs in forks only test and build.

**First publication:** GHCR creates new packages as private. After the first
push, a package administrator must open the organization's Packages page,
select `host-plugins/file-trigger`, and use **Package settings → Change
visibility → Public**. Then rerun the failed publish job. The anonymous pull
check fails until the package is public.

```sh
wash oci pull ghcr.io/cosmonic-labs/host-plugins/file-trigger:latest file_trigger.wasm
```

## Build

```sh
WKG_CONFIG_FILE=../../../wit/wkg-registries.toml wash build
```

`wkg.toml` reads `cosmonic:file-trigger` from [`wit/cosmonic-file-trigger`](../../../wit/cosmonic-file-trigger/)
in this repository. The component is written to
`target/wasm32-wasip2/release/file_trigger.wasm`.

## Run

The plugin needs a host built with the `host-component-plugins` feature, and
wash v2.12.2 or later for plugin volumes. The released `wash` binaries are
built without the feature. Build one from the
[wasmCloud](https://github.com/wasmCloud/wasmCloud) repository:

```sh
cargo build -p wash --features host-component-plugins
```

Mount the folders to watch into the plugin, and point the workload's watches
inside them. For `wash dev`, in the workload project's `.wash/config.yaml`:

```yaml
dev:
  plugins:
    - id: file-trigger
      file: path/to/file_trigger.wasm
      volumes:
        - name: data
          hostPath:
            path: /srv/data
      volumeMounts:
        - name: data
          mountPath: /data
          readOnly: true
  host_interfaces:
    - namespace: cosmonic
      package: file-trigger
      version: "0.1.0"
      interfaces: [handler, reader]
      config:
        watch.orders: /data/orders
```

A relative `hostPath` is resolved against the directory wash runs in. The
same `volumes` and `volumeMounts` go under `host.plugins` for `wash host`.

The plugin logs to stderr with the prefix `file-trigger:` when it starts,
when a workload binds or unbinds, when a watch's folder cannot be read or
recovers, when a watch overflows, and when a delivery does not succeed.

## Test

CI checks formatting for both crates, runs native tests and Clippy, builds the
plugin and test workload, and validates their required exports. A separate
integration job runs the end-to-end test against those components, on a host
built from the pinned wasmCloud v2.13.1 commit
`d3c15be871f65b82a60cd33ba80aa7d450fa7dc7` with Rust 1.100.0 and
`host-component-plugins`. Failed host logs are uploaded as artifacts.

The parsing and the delivery state machine have no dependency on the
filesystem, a clock or the WIT bindings, so their unit tests run on the host:

```sh
cargo test
```

The end-to-end test, [`tests/e2e.rs`](tests/e2e.rs), builds the plugin and the
observer workload, loads both into `wash dev` with
`tests/fixtures/observer/inbox` mounted, and changes files there. It checks
the `started` resync, created, modified, deleted and rename events, settling,
patterns and excluded folders, a subfolder that cannot be read, one event per
path at a time, retry and failure, a handler that runs past its time limit,
every `reader` refusal, symbolic links, and a restart. It takes about 40
seconds:

```sh
WASH=/path/to/wash-with-plugins cargo e2e
```

`cargo e2e` is an alias for `cargo test --test e2e -- --ignored --nocapture`.
Set `FILE_TRIGGER_E2E_PREBUILT=1` to use components already built in their
normal output paths, as CI does.

Not covered end to end: several workloads on one host, overflow, watches
taking turns, and a workload that cannot be called. The state machine tests in
[`src/engine_tests.rs`](src/engine_tests.rs) cover them.

## Layout

- [`src/spec.rs`](src/spec.rs): parsing binding configuration, patterns and durations, and checking `reader` paths.
- [`src/engine.rs`](src/engine.rs): what each watch has seen and delivered, what is due, and what a finished delivery does.
- [`src/plugin.rs`](src/plugin.rs): the WIT bindings, scanning folders, the `reader` export, the lifecycle hooks and the dispatch loop.
- [`tests/e2e.rs`](tests/e2e.rs): the end-to-end test.
- [`tests/fixtures/observer`](tests/fixtures/observer/): the workload it deploys.
