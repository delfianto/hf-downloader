Release 0.3.3.

## Highlights

- Parallel HTTP/1.1 range pipeline: pooled `tcp_nodelay` HTTP/1.1 streams with
  origin-scoped `Authorization` headers open independent TCP connections to redirected
  CDN hosts without leaking Hub credentials.
- Zero piece-stitching disk I/O: replaces temporary `.part.<n>` piece files and
  post-download copying with an ordered sliding-window range pipeline (`-p` / `--parts`,
  default `8`) feeding an 8 MiB buffered sequential `.part` writer with transient
  retry/backoff and parallel `.part` prefix resume.
- Official Hugging Face token discovery: resolves `--token`, `HF_TOKEN`,
  `HUGGING_FACE_HUB_TOKEN`, `hfd.toml`, and `$HF_TOKEN_PATH` / `$HF_HOME/token` /
  `$XDG_CACHE_HOME/huggingface/token` / `~/.cache/huggingface/token`.

## Install

```bash
sudo pacman -U hf-downloader-0.3.3-1-x86_64.pkg.tar.zst
```

## Package

- Package: `hf-downloader`
- Version: `0.3.3-1`
- Architecture: `x86_64`
- Installs: `/usr/bin/hfdl`
- Package group: `tc`

The package belongs to the `tc` group. To hold these locally built packages at their
installed version, add this to `/etc/pacman.conf`:

```ini
IgnoreGroup = tc
```

## Contents

- Installs the `hfdl` CLI to `/usr/bin`.
- Resumable, concurrent flat-file Hugging Face model downloads.

## Notes

See [CHANGELOG.md](CHANGELOG.md) for the full change list.
