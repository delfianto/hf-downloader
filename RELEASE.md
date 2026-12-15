## weight-dl v0.6

**Upgrade note** — `wdl` now discovers only `wdl.toml`. If you already use
that filename, no migration is needed. Otherwise, rename your configuration
file in place before upgrading or pass its path with `--config`.

## Install

On Arch Linux x86_64, download the package below and run

```sh
sudo pacman -U ./weight-dl-0.6.0-1-x86_64.pkg.tar.zst
```

For a source build, extract `weight-dl-0.6.0.tar.gz` and run
`cargo install --locked --path .` inside the extracted directory.
Rust 1.100.1 or later is required.

## Full changelog

## [0.6.0] - 2026-12-15

### Breaking change

- Removed automatic discovery of the legacy configuration filename.
  Rename your existing configuration file to `wdl.toml` in
  `$XDG_CONFIG_HOME` or `~/.config` if you have not already done so.
  Settings and token keys are unchanged.
- A missing default configuration still uses built-in defaults. Pass
  `--config PATH` to use a specific file. An explicitly requested file
  must exist and parse successfully.

## [0.5.0] - 2026-12-15

- Renamed the project to `weight-dl` and the executable from `hfdl` to `wdl`.
- Renamed the default configuration file to `wdl.toml`.
- Added Civitai model IDs, model and version URLs, file selection, and
  SHA-256 verification when a digest is published.
- Grouped providers behind one discovery interface and shared transfer engine.
- Validate full resume ranges, reject conflicting partial paths and avoid
  displaying configuration lines that may contain credentials.

## [0.3.3] - 2026-12-15

### Added

- `-p` / `--parts` CLI option to configure concurrent HTTP range requests per file
  (default: `8`, configurable via `max_parallel_parts_per_job` in the configuration file).
- Official Hugging Face token discovery across `--token`, `HF_TOKEN`, legacy
  `HUGGING_FACE_HUB_TOKEN`, `huggingface_token` in the configuration file, and token files at
  `$HF_TOKEN_PATH`, `$HF_HOME/token`, `$XDG_CACHE_HOME/huggingface/token`, or
  `~/.cache/huggingface/token`.
- Local `fast` Cargo profile (`just fast`) for incremental optimized builds without
  LTO or UPX.

### Changed

- Transfers now run over pooled HTTP/1.1 connections with `tcp_nodelay`, connect/read
  timeouts, and origin-scoped `Authorization` headers so redirected CDN range requests
  open independent TCP streams without leaking credentials.
- Multi-part downloads replace temporary `.part.<n>` piece files and post-download
  stitching with an ordered sliding-window range pipeline (2–16 MiB chunks, bounded
  global stream concurrency, transient retry/backoff, and signed CDN URL reuse/refresh)
  feeding an 8 MiB buffered sequential `.part` writer.
- Interrupted multi-part transfers now resume directly from any validated contiguous
  `.part` prefix instead of restarting from zero or falling back to a single stream.
- Default `max_parallel_parts_per_job` increased from `1` to `8`.

### Packaging

- Arch package staging writes sources and build artifacts under `arch/src` and final
  packages to `arch/pkg`.

## [0.3.2] - 2026-12-12

### Added

- Initial Arch Linux package building from the tagged source archive (`tc` group).
