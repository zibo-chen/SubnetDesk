# Windows user-session display recovery

The host and its capture agent stay in the user session that launched SubnetDesk.
The old OS-service session selector is disabled in this runtime. SubnetDesk does
not transfer a disconnected RDP session to the physical console or another user.
When Windows makes the same session's desktop available again, the existing
connection retries enumeration and capture without restarting SubnetDesk.

RDP minimization can suppress desktop rendering, and a disconnected RDP session
may have no capturable outputs. SubnetDesk defers automatic virtual-monitor
creation while Windows reports that the user session is disconnected.
Reconnect/activate the Windows session if it remains suspended. This recovery is
not a replacement for Windows logon or a guarantee of capture while RDP is suspended.

For headless desktops, automatic virtual-monitor creation also runs during an
authenticated monitor connection, including portable/user-session launches. It
requires Windows 10 build 19041 or later and permission to control the
`usbmmidd_v2` driver. A driver already installed in Windows can be used
automatically. To authorize installation of the bundled driver when a virtual
display is needed, enable **Allow virtual display driver installation** in
**This device → Advanced host settings** on the host. The setting is off by
default, including for portable launches. Failed attempts are logged as
`plug in headless failed` and retried at most once every ten seconds. After a
successful plug, the host logs when the output is still invisible to the current
Windows session. Enumeration waits for the output while the driver interface is
present. If Windows reports that the interface disappeared, the host retries
creation on the same ten-second cadence.
The capture agent can start without displays, waits through empty enumeration,
and recreates a GDI capture context that becomes invalid during a transition.

## Virtual display resolutions

The controller reads the host's Amyuni mode list before opening a new virtual
display. To add resolutions beyond the driver's defaults, configure the modes on
the Windows host before attaching the virtual display. See `idd_instructions.txt`
in the [Amyuni driver package](https://www.amyuni.com/downloads/usbmmidd_v2.zip).
Reconnect to refresh the list. For a display that is already attached, the
controller uses the resolutions Windows reports for that display.

## Validation

`python3 scripts/test_windows_capture_recovery.py` compiles and executes the actual
capture loop with display/capture test doubles, plus the virtual-monitor retry
policy tests. `flutter test test/session_display_recovery_test.dart` checks that
display loss and return preserve the client connection. These checks do not
exercise Windows display drivers or RDP itself.

Before releasing, verify on Windows 10/11 with the packaged driver:

| Scenario | Expected result |
| --- | --- |
| Fresh portable launch with no physical display or installed virtual display driver | The capture agent waits for a display. Enabling driver installation on the host allows the next retry to install the driver and create a virtual output. |
| Headless launch with the virtual display driver already installed | A virtual output can be created on connection with driver installation disabled. |
| RDP minimized, disconnected, then reconnected to the same user session | The SubnetDesk connection waits while outputs are unavailable and resumes when the desktop becomes capturable. |
| SubnetDesk restarted while that RDP session is disconnected | Host and capture agent start. After Windows reactivates the session, the host checks whether it needs a virtual display and the connection can receive its first frame. |
| Driver missing or installation denied, then driver made available | Retry is bounded, errors appear in the host log, and creation resumes after the failure is corrected. |
| Successful monitor plug temporarily invisible | Polling does not keep adding virtual monitors. |
| Multiple Windows users/sessions | No obsolete session selector or cross-session service IPC is used. |
