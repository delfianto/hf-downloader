# hf-downloader 0.3.2-1

Initial proper Arch Linux package release.

## Install

```bash
sudo pacman -U hf-downloader-0.3.2-1-x86_64.pkg.tar.zst
```

## Package

- Package: `hf-downloader`
- Version: `0.3.2-1`
- Architecture: `x86_64`
- Installs: /usr/bin/hfdl
- Package group: `tc`

The package belongs to the `tc` group. To hold these locally built packages at their
installed version, add this to `/etc/pacman.conf`:

```ini
IgnoreGroup = tc
```

## Contents

- Installs the `hfdl` CLI to `/usr/bin`.
- Resumable, concurrent Hugging Face model downloads.
