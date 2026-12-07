# Pi maintenance

Daily app operations use the unprivileged `apps` account through Tailscale SSH.
The tailnet repository controls remote identities and destinations.
The bootstrap profile preserves existing local network access and administrator recovery.
OS maintenance still uses the administrator account.
SD image declarations prepare software and kernel policy.
Physical restore and power-loss recovery require separate hardware observations.

## Prepare reviewed sources

Run the source checks and isolated ARM64 rehearsal before deployment.

```sh
mise x -- just check
mise x -- just monitoring-preflight
mise x -- just source-stage /private/path/source-snapshot
```

The snapshot contains public source files, a standard `source.sha256` manifest, and its SHA-256 identity in `source.id`.
Staging rejects private paths and scans the copied bytes for credentials.
Verification rejects modified, missing, extra, and linked files.
Install the verified ARM64 helper as root-owned `/usr/local/bin/raspberrypi-maintenance` with mode 0755.
Keep the exact source snapshot root-owned and read-only under `/usr/local/share/raspberrypi-maintenance/source`.
Preserve the previous helper and snapshot before replacing them.
Verify the transferred helper checksum and source identity before execution.

```sh
raspberrypi-maintenance source-verify /usr/local/share/raspberrypi-maintenance/source
```

## Daily operations

Connect as `apps` through the machine-local Tailscale SSH host entry.
The account can inspect and restart its app services without sudo.

```sh
raspberrypi-maintenance apps-check
raspberrypi-maintenance apps-restart metrics
raspberrypi-maintenance apps-restart notifications
raspberrypi-maintenance apps-restart agent
raspberrypi-maintenance apps-restart telephone
```

Telephone restart calls the telephone manager's guarded stop before boot.
A rejected stop prevents boot and preserves an active call.
The helper accepts app names rather than arbitrary system units.
The app account can still change its own files and processes.
Use the administrator account for packages, kernel settings, host networking, and recovery.

## Host configuration

Create a private copy of the [synthetic host input](../verification/examples/host.json).
Record the target machine ID, canonical tailnet name, existing Ethernet management addresses, and owned HTTPS routes.
The managed network drop-in uses `eth0` and a private /30 link.
Regular local network addressing remains unchanged.
Each proxy target must be loopback or the fixed management peer.
An explicitly listed alternate permits a verified console handoff without overwriting its route.

```sh
sudo raspberrypi-maintenance host-plan /private/path/host.json
sudo raspberrypi-maintenance host-apply /private/path/host.json /private/path/fresh-host-backup
sudo systemctl reboot
sudo raspberrypi-maintenance host-check /etc/raspberrypi-maintenance/host.json
```

The host update backs up managed files and the native Serve configuration before changing them.
Serve writes use the native LocalAPI concurrency tag and preserve unrelated routes.
The boot argument `cgroup_enable=memory` enables the kernel memory controller while preserving other boot arguments.
The image includes the same argument through the generator's native `for/linux-base/cmdline.d` interface.
After reboot, verify finite limits in the app service cgroups and observe fresh metrics.
The host check verifies machine identity, declared file bytes, HTTPS routes, the memory controller, and the actual source address used to reach the management peer.

## Personal service portal

Add a `label` to each route you want to open from one bookmark in your private host configuration.
The portal lists named routes in configuration order and builds each link from `tailnet_name` and the HTTPS `port`.
Keep proxy targets, credentials, and the generated page in private storage.
The [example configuration](../verification/examples/host.json) includes three named services and an unlisted route.

Preview the example on the administration machine or pass the path to your private configuration.

```sh
mise x -- just portal-preview
mise x -- just portal-preview /private/path/host.json
```

Open `.local/service-portal.html` in a browser.
The example uses synthetic addresses.
After installing the updated maintenance helper, use the normal `host-plan`, `host-apply`, and `host-check` commands.
The first named route enables the generated file at `/var/lib/raspberrypi-maintenance/service-portal.html`.
Host updates replace it atomically and include it in the host backup.
Removing the last label clears the links from an existing portal.

Choose an unused HTTPS port outside the family site and service ports.
Check `tailscale serve status` and the [effective access rules](https://tailscale.com/docs/features/access-control/grants) before enabling the portal.
Grant your account access to the chosen port and verify that the policy denies access to other accounts.
Each destination still requires its own access.
For example, after reserving port `15443`, share the single HTML file with [Tailscale Serve](https://tailscale.com/docs/reference/tailscale-cli/serve#use-https-and-http-servers).

```sh
sudo tailscale serve --bg --https=15443 /var/lib/raspberrypi-maintenance/service-portal.html
```

Bookmark the HTTPS address printed by Serve and open a named service from an authorized device.
To retire the portal, run `sudo tailscale serve --https=15443 off` with the port you selected.

## Restore a host update

```sh
sudo raspberrypi-maintenance host-restore /private/path/host-backup
sudo raspberrypi-maintenance host-recover
```

Restoration changes only managed files and routes changed by the recorded update.
A later change to a managed file or route prevents restoration of the conflicting value.
An interrupted update blocks another update until recovery completes.
If Tailscale is unavailable, the command restores the files first.
When Tailscale returns, repeat `host-restore` with the same backup for an explicit restoration.
Run `host-recover` to finish an interrupted update with a pending backup.
Use the administrator account and local network path to recover access.

The native [Tailscale client](https://github.com/tailscale/tailscale/blob/v1.104.5/client/local/serve.go) defines Serve concurrency behavior.
The [Raspberry Pi kernel discussion](https://github.com/raspberrypi/linux/issues/6980) explains memory-controller enablement.
The [systemd network target guidance](https://systemd.io/NETWORK_ONLINE/) explains the rootless runtime's boot dependency.

## Wired network recovery

After five failures in ten seconds, networkd [stops reconfiguring a failed link](https://github.com/systemd/systemd/blob/v257.13/src/network/networkd-link.c#L443-L464) and stops its Dynamic Host Configuration Protocol (DHCP) client.
It still [accepts a manual reconfigure](https://github.com/systemd/systemd/blob/v257.13/src/network/networkd-link-bus.c#L651-L673).
The `wired-network-recovery.timer` unit runs `raspberrypi-maintenance network-recover` as root 30 seconds after each run.
The helper reads `networkctl status --json=short eth0` and treats a failed link, a missing DHCPv4 address, or a missing IPv4 default route as a fault.
A status query that fails, runs longer than 20 seconds, or returns an unreadable description is also a fault, because an unresponsive networkd can't describe the link.
Only a readable description of a managed link without carrier causes no action.
When a fault lasts three minutes, the helper runs `networkctl reconfigure eth0`.
If the fault persists two minutes later, or the command fails, the helper restarts `systemd-networkd.service`.
A new round starts at least 10 minutes after the previous one.
Each unsuccessful round doubles that interval up to one hour, so a persistent fault gets rounds 20 minutes, 40 minutes, and then every hour apart.
Recovery continues while the fault remains.
The helper records its progress in `/run/raspberrypi-maintenance/network-recovery.json` before each action, so each boot starts fresh.
While another host maintenance operation holds the host lock, a run records a deferral and acts on a later run.

The service skips its runs while `/usr/local/bin/raspberrypi-maintenance` or the image's `/etc/systemd/network/01-eth0.network` is absent.
An older helper without `network-recover` fails each run, so install the current helper before applying the bootstrap declarations.
After applying, verify the units, the timer schedule, and a quiet journal.

```sh
sudo systemd-analyze verify /etc/systemd/system/wired-network-recovery.service /etc/systemd/system/wired-network-recovery.timer
systemctl is-enabled wired-network-recovery.timer
systemctl is-active wired-network-recovery.timer
systemctl list-timers wired-network-recovery.timer
journalctl --unit wired-network-recovery.service --since -10min
```

On a healthy link, the journal query prints no entries because [`LogLevelMax=notice`](https://www.freedesktop.org/software/systemd/man/257/systemd.exec.html#LogLevelMax=) drops routine start and finish messages.
Each detection, action, and recovery appears as a warning or notice entry, and a failed run appears as an error.

To exercise a fault, delete only the IPv4 default route, which keeps the local network address.
Tailscale connections that need the default route stop until recovery, so keep a local-network SSH session open.
Arm a guard that reconfigures the link if recovery doesn't happen.

```sh
sudo systemd-run --unit=network-exercise-guard --on-active=20min /usr/bin/networkctl reconfigure eth0
sudo ip -4 route del default dev eth0 table main
journalctl --follow --unit wired-network-recovery.service
```

Expect a detection entry within 30 seconds, one reconfigure about three minutes later, and a recovery entry on the next run.
Then stop the guard with `sudo systemctl stop network-exercise-guard.timer`.
If networkd restores the route by itself, the journal shows no action and the exercise doesn't test recovery.

## Routine journal lines

A measured journal entry rewrote 20 to 37 pages of 16 KiB in the memory-mapped journal files on the SD card.
A drop-in for `tailscaled.service` sets [`LogFilterPatterns=`](https://www.freedesktop.org/software/systemd/man/257/systemd.exec.html#LogFilterPatterns=) to drop the `magicsock: disco: node … now using` line that tailscaled writes for each peer path change.
The pattern matches only at the start of a message, so SSH audit lines that quote it stay in the journal.
The ntfy configuration logs its `manager` tag at warning level, because journald doesn't apply `LogFilterPatterns=` to units of a user manager.
ntfy reads the setting at startup, so run `raspberrypi-maintenance apps-restart notifications` as `apps` after `monitoring-apply`.

Applying the profile doesn't restart tailscaled, because a restart ends every Tailscale SSH session.
Reload the unit files, schedule the restart outside the current session, reconnect, and confirm that SSH lines still appear.

```sh
sudo systemctl daemon-reload
sudo systemd-run --unit=tailscaled-journal-filter --on-active=10s /usr/bin/systemctl restart tailscaled.service
journalctl --unit tailscaled.service --since -5min
```

Reverting the declaration leaves the drop-in in place, and `host-restore` doesn't manage it.
To see path changes while diagnosing connectivity, delete `/etc/systemd/system/tailscaled.service.d/50-journal-filter.conf` and restart tailscaled with the same commands.
