---
date: 2026-12-08
status: accepted
---

# Keep routine state in memory between checkpoints

## Context

journald, the Beszel hub, and `humidity-monitor` still wrote about 2–3 GiB a day to the SD card.
Losing six hours of data on power loss is acceptable.
The hub stays on the Pi, and tailscaled and kernel writeback stay unchanged.

## Decision

journald writes to `/run` after boot and flushes to `/var` every six hours and at shutdown.
Both apps keep data in memory.
A state unit restores the newest SD snapshot before each app starts and saves a synced snapshot after it stops.
A six-hour timer restarts each app around a save, and failures notify ntfy.
An app without data refuses to start.

## Alternatives

The status quo keeps the wear.
A read-only root overlay loses app and Tailscale state at reboot and complicates updates.
A solid-state drive, moving the hub, and tailscaled changes are out of scope.

## Consequences

A power loss loses up to six hours, and `humidity-monitor` may repeat a notification.
Checkpoints interrupt the apps for seconds.
The `apps` account can't read its own journal.
Reconsider if that loss becomes unacceptable.

## Confirmation

Unit tests, the repository check, both rehearsals, and Pi restart, checkpoint, and reboot checks.
