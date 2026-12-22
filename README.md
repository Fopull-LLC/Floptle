# Floptle 0.122.0-rc2 — Linux x86_64 engine drop

Install: extract `engine/floptle-0.122.0-rc2-linux-x86_64.tar.gz` into `~/.local/share/floptle/versions/0.122.0-rc2/` (and the same tarball into `~/.local/share/floptle/templates/0.122.0-rc2/linux-x86_64/` for exports), check it against SHA256SUMS, and run `floptle --version`. This branch is deleted once the build is installed.

```sh
sha256sum -c SHA256SUMS
for d in ~/.local/share/floptle/versions/0.122.0-rc2 ~/.local/share/floptle/templates/0.122.0-rc2/linux-x86_64; do
  mkdir -p "$d" && tar -C "$d" -xzf engine/floptle-0.122.0-rc2-linux-x86_64.tar.gz
done
~/.local/share/floptle/versions/0.122.0-rc2/floptle --version   # Floptle 0.122.0-rc2
```

Built from `claude/svg-eviction-0.122.0-rc2` at commit b631cdd (see `version.json` in the tarball). What changed: `docs/releases/v0.122.0-rc2.md` on that branch.

The tarball holds `floptle`, `floptle-player`, `floptle-player-steam`, `libsteam_api.so` and `version.json`, laid out as the rc1 drop. The binaries need glibc 2.35 or newer (Ubuntu 22.04 and later), as rc1's do.
