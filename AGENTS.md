# weight-dl contributor guide

## Scope

`wdl` is a small, flat-file Hugging Face and Civitai model downloader. Keep it focused:
do not add cache/blob storage, symlinks, manifests, a server, a TUI, or proxy
management unless the requested task explicitly expands that scope.

The untracked `HuggingFaceModelDownloader/` directory is a Go reference only;
do not edit it as part of work on `wdl`.

## Layout

- `src/cli.rs`: command-line arguments and repository validation.
- `src/config.rs`: TOML config discovery and precedence.
- `src/providers.rs` and `src/providers/`: provider routing, discovery, and URL/status handling.
- `src/http.rs`: shared HTTP client and origin-scoped authentication.
- `src/plan.rs`: file selection, remote-path safety, output layout.
- `src/transfer.rs` and `src/transfer/`: concurrent streaming, resume, and atomic completion.
- `src/tui.rs`: interactive file selection prompt.
- `tests/live_hub.rs`: opt-in live discovery tests; never download model data.

## Behavior contracts

- Default output is flat. Detect basename collisions before any transfer and
  direct users to `--repo-dir`.
- Treat all server-provided remote paths as untrusted. Preserve remote
  directories only under `--repo-dir` after validating paths.
- A completed matching-size destination is skipped. Interrupted data remains
  as a local `.part` file and resumes only after HTTP range validation.
- Default selection includes model artifact extensions and shard index JSON
  companions. Excludes always override includes.
- Configuration precedence is CLI, then `HF_TOKEN`, then TOML defaults.
  Missing implicit config is normal; a requested config must parse correctly.

## Rust builds

Run commands from the repository root. Use `cargo check` for quick feedback.

| Task | Command |
| --- | --- |
| Build for development | `just build --debug` |
| Run `wdl` in development | `just run` followed by program arguments |
| Build with moderate optimization and incremental compilation | `just fast` |
| Run the optimized local build | `cargo run --profile fast --bin wdl -- <args>` |
| Build for distribution with UPX | `just build` |

The optional `fast` profile skips LTO and UPX. It creates separate artifacts
under `target/fast/`. Keep `just install` on the release build.

Keep CPU and linker flags in Cargo configuration. Switching `RUSTFLAGS`
between commands can force a rebuild. For slow builds, start with
`cargo build --timings` and check `sccache --show-stats` when available.

In the shared checkout, local dev and test builds use incremental compilation.
The 20 GiB limit applies only to `sccache`. Weekly cleanup removes
incremental state after 7 days without writes and other intermediates after
30 days. Avoid routine `cargo clean` calls so the next build can reuse work.

## Verification

Run these before handing off a change:

```sh
just format --check-only
just lint
just test
just build
```

`just test --integration` contacts public Hugging Face metadata endpoints and is opt-in.
It must use `--dry-run`; do not make it part of the normal CI gate.

## Style

Use `cargo fmt`; CI treats all Clippy warnings as errors. Add focused unit
tests for parser, selection, path, or transfer changes. Never put credentials
or real tokens in test fixtures, documentation, logs, or commits.
