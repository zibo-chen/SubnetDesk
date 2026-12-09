# Linux host readiness

SubnetDesk shows host-readiness warnings when the current Linux environment may
prevent reliable incoming remote-control sessions. These warnings do not affect
outgoing connections.

## SELinux

When SELinux is enforcing, its policy may block screen capture, input injection,
or background-service access even if SubnetDesk itself is running.

1. Check the recent denial records with `sudo ausearch -m AVC -ts recent`.
2. Confirm that the denial was produced while reproducing the SubnetDesk issue.
3. Add the narrowest local policy required for that operation. Do not disable
   SELinux globally as a first troubleshooting step.

You can dismiss this warning after the host policy has been configured.

## Wayland session

On a Wayland desktop that supports RemoteDesktop portal version 2, authorize
screen sharing and input control once and allow the compositor to remember the
choice. When incoming access is configured, SubnetDesk attempts to restore the
grant at startup. Enable start on login to have SubnetDesk do this after sign-in.

The compositor may ask for permission again if it cannot restore the session,
for example after the grant is revoked or the selected display changes. Desktop
environments without persistent portal grants still require interactive approval.

Use **Clear Wayland screen selection** in Settings to forget the saved selection
and end the active screen-sharing session. Incoming control requires a new local
authorization after clearing it.

## Wayland login screen

The standard package starts the host in the signed-in desktop session. It
cannot accept incoming connections before sign-in or after logout.

SubnetDesk reports the login-screen warning separately from the current desktop
session because the greeter and the signed-in desktop can use different display
servers.

## Experimental DRM capture service

Install the experimental `subnetdesk-unattended-wayland-*-x86_64.deb` for this
workflow. Local Debian builds select the same package with `--drm`. The package
installs `subnetdesk-wayland-drm.service`, which administrators can enable with
`sudo systemctl enable --now subnetdesk-wayland-drm.service`. The service provides
a local capture source to SubnetDesk on the active seat. The separate greeter
host below handles incoming connections before sign-in.

To make a Wayland greeter reachable before sign-in, configure a dedicated
greeter host. The host needs a DRM display and `/dev/uinput`. Substitute the
account used by the display manager for `Debian-gdm` in this example. Use a
separate LAN password for the greeter.

```bash
greeter=Debian-gdm
profile="/var/lib/subnetdesk-wayland-greeter-$greeter"
sudo install -d -m 0700 -o "$greeter" "$profile"
sudo -v
read -rs -p 'Greeter LAN password: ' greeter_password
printf '\n'
printf '%s\n' "$greeter_password" |
  sudo -n -u "$greeter" env SUBNETDESK_DATA_DIR="$profile" \
  /usr/bin/subnetdesk --configure-wayland-greeter login
unset greeter_password
sudo systemctl enable --now "subnetdesk-wayland-greeter@$greeter.service"
```

Connect to the host address on port 21119 as `login`. The greeter host handles
screen, keyboard and pointer only. It stops accepting connections when the
greeter stops owning seat0, so the signed-in desktop uses its own host and
credentials. Restart the greeter unit after changing its credentials.
