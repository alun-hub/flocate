# Shared System Index Architecture & Security Model

**Updated:** 2026-12-19 12:00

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
   (root-only) unless the admin has created the system group `flocate` (section 3), and user indexes live in `~/.cache/flocate/index.floc` (`0600`).
2. **Never setuid-root:** `flocate` must never be installed setuid-root.
3. **Zero path leakage:** When a non-root user searches the shared system index (included by
   default, or alone with `flocate --system`),
   they must only see entries whose parent directory they can list and traverse (`R_OK | X_OK`)
   and whose path passes `lstat(2)` under their real credentials.
4. **No `--no-check` bypass:** Visibility checks are mandatory for every entry from the shared
   index when searched by a non-root user, regardless of `--no-check`.
5. **No indirect leakage:** Hidden entries are removed before matches are counted, cut off or read,
   so result counts do not reveal them. `--stats` only counts what the user may see.

---

## 2. Evaluated Approaches

| Approach | Security | Performance | Complexity | Verdict |
|---|---|---|---|---|
| **A. User-only index (default)** | Strongest (no shared data) | Fast | Minimal | Default out of the box |
| **B. Setgid `flocate` + immediate `setresgid` drop + `access`/`lstat` filter** (same model as `plocate`) | High (small privileged window: single `open` of hardcoded path) | Native `mmap` speed (~6 ms/1M entries) | Low | **Implemented** |
| **C. Dedicated local socket daemon (`flocated`)** | Strongest isolation (user never maps full index) | Extra IPC latency + persistent daemon | High | Optional future work |

### Why Approach B?
- Mirrors the battle-tested `plocate` / `mlocate` design on Linux.
- In the process that searches, the elevated group (`flocate`) is held **only** across a single `open("/var/cache/flocate/index.floc", O_RDONLY | O_NOFOLLOW | O_CLOEXEC)` call at startup.
- Immediately after `open()`, `flocate` calls `setresgid(rgid, rgid, rgid)` permanently dropping
  group `flocate` before parsing `config.toml`, reading files for `--grep` or preview, or printing output.
- The Web UI and the TUI keep running, and must notice when root has replaced the index. See the helper below.
- Because the user process never retains `egid == flocate`, `/proc/self/mem`, preview reads, and
  content grep are strictly bounded by the kernel's normal discretionary access checks.

### The helper of long-running programs

Before dropping the group, the Web UI and the TUI `fork` a small process that keeps it
(`src/system_index.rs`). One-shot searches do not.

- It only makes system calls in a loop: wait for a byte on a private `SOCK_SEQPACKET` socket pair, `open` the same
  hardcoded path with the same flags, and hand over the descriptor (`SCM_RIGHTS`). It reads neither the index,
  configuration, arguments, environment nor anything else from the user, and ignores the value of the byte.
- The socket is `O_CLOEXEC`, so editors and other child processes do not get it. Like the main process, the helper is not
  dumpable, so the user cannot attach to it or take its descriptors through `/proc` or `pidfd_getfd(2)`.
- A program that did get the socket would only get what the main process has already mapped: the index.
- It exits when the main process does. If it cannot be started or is killed, the program keeps the index it has.
- The new index is validated and filtered exactly like the first one.

*Note on residual risk of Approach B:* While the index file descriptor is mapped in the process's
address space, a user with `ptrace` disabled (`PR_SET_DUMPABLE=0`, set automatically by Linux for
setgid binaries!) cannot dump it, and `O_CLOEXEC` prevents leaking the fd to child processes.
For multi-tenant high-security hosts where even same-process mmap of the full index is unacceptable,
stick with **Approach A** (user-only indexes + readable system directories like `/etc` and `/usr` in
the user's own `config.toml`).

---

## 3. Enabling the Shared System Index

### RPM package

The package creates the system group `flocate` (via `sysusers.d`), installs `/usr/bin/flocate` as
`root:flocate` `2755` and creates `/var/cache/flocate`. No index is built on installation. The
shared index becomes available as soon as root builds it:

```bash
sudo flocate --update                               # now
sudo systemctl enable --now flocate-update.timer    # daily
flocate ngnix @conf                                 # as any user
```

To keep the system index private to root, set `db_path` in `/etc/flocate/config.toml` to another
root-only location (e.g. `/var/lib/flocate/index.floc`) and delete `/var/cache/flocate/index.floc`.

### Manual installation (tarball or source)

```bash
# 1. Create dedicated system group
sudo groupadd --system flocate

# 2. Build the system index as root (written as root:flocate 0640 because the group exists)
sudo flocate --update

# 3. Grant setgid-flocate to the binary (NOT setuid!)
sudo chgrp flocate /usr/bin/flocate
sudo chmod 2755 /usr/bin/flocate

# 4. Query the shared system index as any normal user
flocate ngnix @conf
flocate -i
```

Every `flocate --update` run by root, including systemd's `flocate-update.service`, sets
`/var/cache/flocate` to `root:flocate` `0750` and the index to `root:flocate` `0640`. No unit
overrides are needed.

Notes:
- The group must be a *system* group (GID below 1000). A regular group named `flocate` is ignored
  and the index stays `0600`.
- Do not add users to the `flocate` group: members can read the raw index and thereby every
  filename on the host, bypassing the visibility filter.
- After replacing a manually installed binary, repeat step 3.
- To stop sharing a manual installation, run `sudo groupdel flocate`, `sudo chmod 0755 /usr/bin/flocate` and
  `sudo flocate --update`.
