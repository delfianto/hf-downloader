# weight-dl

`wdl` is a focused Rust downloader for Hugging Face and Civitai model artifacts. It writes
files directly to a directory; it does not create a Hugging Face cache, blobs,
symlinks, manifests, or persistent metadata.

## Install

### Build from source

Source builds require Rust 1.100.1 or later. The executable is now `wdl`.
Update scripts that invoke `hfdl` or `hfd`.

```sh
git clone https://github.com/delfianto/weight-dl.git
cd weight-dl
cargo install --path .
# or: just install
```

### Arch Linux (x86_64)

Download the [weight-dl v0.5 Arch package](https://github.com/delfianto/weight-dl/releases/download/v0.5/weight-dl-0.5.0-1-x86_64.pkg.tar.zst)
and install it with

```sh
sudo pacman -U ./weight-dl-0.5.0-1-x86_64.pkg.tar.zst
```

The package installs `/usr/bin/wdl`. To build the package from the verified
source archive, run `makepkg -si` in the `arch/` directory of the `v0.5` checkout.

## Usage

### Hugging Face

```sh
wdl black-forest-labs/FLUX.1-dev-FP8
# writes ./flux1-dev-fp8.safetensors
```

By default wdl selects `.safetensors`, `.gguf`, `.bin`, `.pt`, `.pth`, `.ckpt`,
and `.onnx` files, plus shard index companions such as
`.safetensors.index.json`, and writes their basenames into the output directory.

```sh
wdl org/model -o models -r main -j 8 -p 8
wdl org/model --all --repo-dir -o models
wdl org/model -i Q4           # downloads all matching Q4 GGUFs
wdl org/model -i Q4_K_M       # downloads only that specific quant
wdl org/model -i 'weights/**' -e '*.json'
wdl org/model -y              # bypass interactive selection prompt
wdl org/private-model -t "$HF_TOKEN"
```

When running `wdl org/model` interactively without `--include`, an interactive
TUI selection prompt lets you choose which files to download.

`--all` selects every file. `--include` and `--exclude` match remote relative
paths using glob, substring, or regex patterns (excludes win). Flat output
refuses basename collisions; use `--repo-dir` to write to
`<output>/<owner>/<repo>/` while preserving remote directories. Use `-y` /
`--yes` to skip interactive selection and download all matching artifacts.

Authentication resolves in order: `--token`, `HF_TOKEN` (or legacy
`HUGGING_FACE_HUB_TOKEN`), `huggingface_token` in `wdl.toml`, and the official
Hugging Face CLI token file (`$HF_TOKEN_PATH`, `$HF_HOME/token`,
`$XDG_CACHE_HOME/huggingface/token`, or `~/.cache/huggingface/token`). Use
`--endpoint` for a compatible Hub endpoint. Downloads resume from local `.part`
files when the server validates byte ranges, and completed same-size files are
skipped.

### Civitai

Use a numeric model ID or a model page to download the primary file from the
first listed version. If no file is marked primary, wdl uses the first file.
Pin a version with a `modelVersionId` link, a version API URL, or a direct
download link. Both `civitai.red` and `civitai.com` links work.

```sh
wdl civitai:12345 -o models/loras
wdl 12345 --all --dry-run --json
wdl 'https://civitai.com/models/12345?modelVersionId=67890' -o models
wdl https://civitai.red/api/v1/model-versions/67890 -i '*.gguf'
wdl https://civitai.com/api/download/models/67890 --repo-dir
```

Use `--all`, `--include`, or `--interactive` to select other files from the
version. Exclusions still win. A direct download link targets one file and
its query must match a unique published variant. By default files go directly
into the output directory. `--repo-dir` adds `civitai/<version-id>/`.

Civitai authentication uses `--civitai-api-key`, then `CIVITAI_API_KEY`,
`CIVITAI_TOKEN`, then `civitai_api_key` in `wdl.toml`. Keep keys out of URLs.
Hugging Face credentials are separate. Metadata requests start at
`https://civitai.red` and can fall back to `https://civitai.com` on connection
or server errors. Set `--endpoint` or `CIVITAI_BASE_URL` to use a single
trusted API origin that will receive the Civitai key.

Dry runs use metadata only, so sizes are estimates. For transfers, wdl
checks the exact byte count with a range request and uses the same parallel
downloads and `.part` resume logic as Hugging Face. When Civitai publishes
a SHA-256 digest, wdl verifies it before skipping an existing file or
renaming a completed download.

### Transfer behavior

Both providers share the same output checks. Before downloading, wdl checks
that no planned file overlaps another file, its temporary `.part` path, or
a directory it needs. Use a trusted output directory. Existing destinations
and partial files must be regular files.

A resumed response must match the requested start, end and total byte count.
A server that ignores a range can serve a fresh download in one stream.
When resuming, wdl leaves the existing prefix intact and reports an error
instead. Parallel downloads use up to 32 concurrent range reads across jobs.

## Configuration

By default wdl reads `$XDG_CONFIG_HOME/wdl.toml`, falling back to
`~/.config/wdl.toml` on Linux and macOS. If `wdl.toml` is missing, wdl also checks
`hfd.toml` in the same directory for backward compatibility. Pass
`--config /path/to/wdl.toml` to use another file.

```toml
# Defaults for downloads that do not pass -j.
max_download_jobs = 4

# Concurrent HTTP range requests per model file (when -p is omitted). Default: 8.
max_parallel_parts_per_job = 8

# Used when neither --token nor HF_TOKEN is provided.
huggingface_token = "hf_..."
```

Run `wdl --help` for the complete command reference.

## Development

`src/providers.rs` routes references to `huggingface.rs` or `civitai.rs`.
Each provider returns a `Discovery` with its HTTP client, repository layout
and candidate files.
`http.rs` scopes credentials to the configured origin. `plan.rs` applies
selection and checks output paths. `transfer.rs` schedules files and owns
local writes, verification and completion. Its `request` module handles
retries and response validation, and `parallel` orders concurrent ranges
before writing.

### Adding a provider

1. Add a module under `src/providers/` that parses its references, resolves
   metadata and returns a `Discovery`. Set each file's download URL, default
   selection, optional SHA-256 and whether the size needs an HTTP probe.
2. Register the module and its `Provider` variant in `src/providers.rs`.
   Route its references before the Hugging Face fallback and handle its
   HTTP statuses and download response checks in the two match expressions.
3. Add offline tests for routing, invalid references and file selection.
   Keep provider credentials separate and download URLs out of JSON plans.

### Verification

Run the offline checks with

```sh
just full-gate
```

Optional live discovery tests use public Hub metadata only—never model downloads:

```sh
just test --integration
```
