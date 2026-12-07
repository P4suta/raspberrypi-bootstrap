---
date: 2026-12-07
status: proposed
---

# Recover wired networking after networkd failures

## Context

After a storage stall, networkd marked `eth0` failed and stopped renewing its address lease.
The Pi went offline for three days when the lease expired.
networkd [accepts a manual reconfigure](https://github.com/systemd/systemd/blob/v257.13/src/network/networkd-link-bus.c#L651-L673) of a failed link, but nothing requested one.

## Decision

A timer runs the maintenance helper every 30 seconds.
A failed link, missing DHCPv4 address, missing IPv4 default route, or unavailable networkd status lasting three minutes starts a round with `networkctl reconfigure eth0`.
A networkd restart follows when the fault persists two minutes or the command fails.
Rounds start at least ten minutes apart and back off to one hour without stopping.
Missing carrier on a managed link causes no action.

## Alternatives

A watchdog reboot also recovers but interrupts every service.
The status quo needs someone at the device.

## Consequences

Each round interrupts wired traffic, including Tailscale.
Progress lives in `/run`, so a reboot starts fresh.
Reconsider if networkd retries failed links itself.

## Confirmation

Unit tests cover the decisions, and the repository check rejects altered units.
On the device, a healthy link stays quiet and a fault exercise shows one reconfigure followed by recovery.
