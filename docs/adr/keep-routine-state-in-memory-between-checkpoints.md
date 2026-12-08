---
date: 2026-12-08
status: accepted
---

# Keep routine state in memory between checkpoints

## Context

journald, the Beszel hub, and `humidity-monitor` still wrote about 2–3 GiB a day to the SD card.
Losing up to six hours of logs and measurements on a power loss is acceptable.
tailscaled and kernel writeback stay unchanged.

## Decision

journald writes to `/run` after boot and flushes to `/var` every six hours and at shutdown.
Both apps keep their data in the `apps` runtime directory.
A state unit restores the newest SD snapshot before each app starts and saves a synced generation after it stops.
A six-hour timer saves each app between a stop and a start, and failures notify ntfy.
An app without data refuses to start.

## Alternatives

A read-only root overlay loses app and Tailscale state at reboot and complicates updates.
A solid-state drive and tailscaled changes are out of scope.

## Consequences

A power loss loses up to six hours, and `humidity-monitor` may repeat a notification.
Checkpoints interrupt the apps for seconds.
The `apps` account can't read its own journal.
Reconsider if the loss window becomes unacceptable.

## Confirmation

Unit tests, the repository check, both rehearsals, and native restart, checkpoint, and reboot checks.
