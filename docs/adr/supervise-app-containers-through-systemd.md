---
date: 2026-12-07
---

# Supervise app containers through systemd

## Status

Proposed.

## Context

Each Podman health check run writes about 400 KiB to the libpod database on the SD card.
The drawing app's check validated a read-only nginx configuration, and its failure action was `none`.
Nothing read the health status.

## Decision

Every app container declares [`HealthCmd=none`](https://docs.podman.io/en/v5.4.2/markdown/podman-systemd.unit.5.html#healthcmd), which also turns off a check that a future image defines.
Podman 5.4.2 still creates a transient timer for `HealthCmd=none`, so each container also declares [`HealthInterval=disable`](https://docs.podman.io/en/v5.4.2/markdown/podman-run.1.html#health-interval-interval), which sets up no timer.
systemd restarts a failed container through `Restart=on-failure`.
Hang detection, where an app needs it, belongs to systemd watchdog notifications.
The repository check rejects other health keys, health flags in `PodmanArgs`, `Notify=healthy`, and containers without a restart policy.

## Alternatives

A check every five minutes still writes about 110 MiB a day for each container.
Moving the health log to memory leaves the database writes of each run.

## Consequences

A process that stops responding without exiting stays undetected until its app sends watchdog notifications.

## Confirmation

After deployment, Podman reports no health check and records no `health_status` events.
The `apps` user manager runs no transient health timer for an app container.
