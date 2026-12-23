# Floptle 0.122.0-rc3 — Linux x86_64 engine drop

Install: extract `engine/floptle-0.122.0-rc3-linux-x86_64.tar.gz` into `~/.local/share/floptle/versions/0.122.0-rc3/` (and the same tarball into `~/.local/share/floptle/templates/0.122.0-rc3/linux-x86_64/` for exports), check it against SHA256SUMS, and run `floptle --version`. This branch is deleted once the build is installed.

```sh
sha256sum -c SHA256SUMS
for d in ~/.local/share/floptle/versions/0.122.0-rc3 ~/.local/share/floptle/templates/0.122.0-rc3/linux-x86_64; do
  mkdir -p "$d" && tar -C "$d" -xzf engine/floptle-0.122.0-rc3-linux-x86_64.tar.gz
done
~/.local/share/floptle/versions/0.122.0-rc3/floptle --version   # Floptle 0.122.0-rc3
```

Built from `claude/svg-0.122.0-rc3` at commit eec689d (see `version.json` in the tarball). What changed: `docs/releases/v0.122.0-rc3.md` on that branch.

The tarball holds `floptle`, `floptle-player`, `floptle-player-steam`, `libsteam_api.so` and `version.json`, laid out as the rc1 and rc2 drops. The binaries need glibc 2.35 or newer (Ubuntu 22.04 and later), as rc1's and rc2's do.
