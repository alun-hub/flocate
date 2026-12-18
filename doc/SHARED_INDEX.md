# Shared System Index Architecture & Security Model

**Updated:** 2026-12-18 20:39

This document summarizes the security trade-offs and implementation for sharing a root-built
system index (`/var/cache/flocate/index.floc`) with unprivileged local users.

---

## 1. Threat Model

When `root` runs `flocate --update`, `/var/cache/flocate/index.floc` indexes the entire `/`
filesystem, including private paths such as `/root/.ssh/*`, `/etc/shadow`, and other users'
home directories (`/home/alice/private/*`).

If `/var/cache/flocate/index.floc` were world-readable (`0644`), any local user could bypass
directory permissions and enumerate every filename on the host simply by reading the file.

### Security Invariants
1. **Default isolation:** By default, `/var/cache/flocate/index.floc` is created with mode `0600`
   (root-only) and user indexes live in `~/.cache/flocate/index.floc` (`0600`).
2. **Never setuid-root:** `flocate` must never be installed setuid-root.
3. **Zero path leakage:** When a non-root user queries the shared system index (`flocate --system`),
   they must only see entries whose parent directory they can list and traverse (`R_OK | X_OK`)
   and whose path passes `lstat(2)` under their real credentials.
4. **No `--no-check` bypass:** Visibility checks are mandatory for non-root `--system` queries
   regardless of `--no-check`.

---

## 2. Evaluated Approaches

| Approach | Security | Performance | Complexity | Verdict |
|---|---|---|---|---|
| **A. User-only index (default)** | Strongest (no shared data) | Fast | Minimal | Default out of the box |
| **B. Setgid `flocate` + immediate `setresgid` drop + `access`/`lstat` filter** (same model as `plocate`) | High (small privileged window: single `open` of hardcoded path) | Native `mmap` speed (~6 ms/1M entries) | Low | **Implemented for `--system`** |
| **C. Dedicated local socket daemon (`flocated`)** | Strongest isolation (user never maps full index) | Extra IPC latency + persistent daemon | High | Optional future work |

### Why Approach B?
- Mirrors the battle-tested `plocate` / `mlocate` design on Linux.
- The elevated group (`flocate`) is held **only** across a single `open("/var/cache/flocate/index.floc", O_RDONLY | O_NOFOLLOW | O_CLOEXEC)` call at startup.
- Immediately after `open()`, `flocate` calls `setresgid(rgid, rgid, rgid)` permanently dropping
  group `flocate` before parsing `config.toml`, reading files for `--grep` or preview, or printing output.
- Because the user process never retains `egid == flocate`, `/proc/self/mem`, preview reads, and
  content grep are strictly bounded by the kernel's normal discretionary access checks.

*Note on residual risk of Approach B:* While the index file descriptor is mapped in the process's
address space, a user with `ptrace` disabled (`PR_SET_DUMPABLE=0`, set automatically by Linux for
setgid binaries!) cannot dump it, and `O_CLOEXEC` prevents leaking the fd to child processes.
For multi-tenant high-security hosts where even same-process mmap of the full index is unacceptable,
stick with **Approach A** (user-only indexes + readable system directories like `/etc` and `/usr` in
the user's own `config.toml`).

---

## 3. Enabling the Shared System Index (Optional Admin Setup)

```bash
# 1. Create dedicated system group
sudo groupadd --system flocate

# 2. Build the system index as root
sudo flocate --update

# 3. Allow group read on the cache dir & system index
sudo chgrp flocate /var/cache/flocate /var/cache/flocate/index.floc
sudo chmod 0750 /var/cache/flocate
sudo chmod 0640 /var/cache/flocate/index.floc

# 4. Grant setgid-flocate to the binary (NOT setuid!)
sudo chgrp flocate /usr/bin/flocate
sudo chmod 2755 /usr/bin/flocate

# 5. Query the shared system index as any normal user
flocate --system ngnix @conf
flocate --system -i
```

When using systemd's `flocate-update.service`, add `Group=flocate` and `UMask=0027` if you want
daily updates to preserve `root:flocate` ownership automatically.
