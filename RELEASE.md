## weight-dl v0.5

The downloader now supports Hugging Face and Civitai. The command has changed
from `hfdl` to `wdl`. Update your scripts. Existing `hfd.toml` settings still
work when `wdl.toml` is absent.

```sh
wdl org/model --dry-run
wdl civitai:12345 --all --dry-run --json
```

Both providers share parallel transfers, retries and resumable `.part` files.
The downloader checks the full byte range before resuming and verifies
Civitai SHA-256 hashes when available. Set `CIVITAI_API_KEY` for Civitai
and `HF_TOKEN` for Hugging Face.

## Install

On Arch Linux x86_64, download the package below and run

```sh
sudo pacman -U ./weight-dl-0.5.0-1-x86_64.pkg.tar.zst
```

For a source build, extract `weight-dl-0.5.0.tar.gz` and run
`cargo install --locked --path .` inside the extracted directory.
Rust 1.100.1 or later is required.
