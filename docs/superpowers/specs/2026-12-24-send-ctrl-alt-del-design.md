# Sending Ctrl+Alt+Del to Windows

## Intent

From the Mac, raise the Ctrl+Alt+Del screen on the Windows PC: to unlock a PC that asks for it,
or to reach Task Manager and the sign-out screen. Windows ignores an injected Ctrl+Alt+Del, so
pressing the keys does nothing today.

## Goals

- Pressing Ctrl+Alt+Del while controlling Windows raises the screen. On a Mac keyboard with the
  default modifier mapping that is Control+Option+fn+delete.
- A tray menu item "Send Ctrl+Alt+Del to the other computer" does the same.

## Non-goals

- The portable exe, and the installed app with the service setting off: Windows allows this only
  to a service. The request is logged and nothing else happens.
- A Windows-to-Windows keyboard combination (the controlling Windows takes Ctrl+Alt+Del itself).
  The menu item works there.
- A separate shortcut of our own, or a setting.

## Behaviour

- **Keys:** the Windows engine notices an injected Delete going down while an injected Ctrl and
  Alt are held (after modifier remapping). Once per press: auto-repeat does not raise it again.
  The keys are injected as before.
- **Menu:** shown while connected (also while forwarding or controlled) to a Windows peer and
  sharing is on. It does not need the cursor to be on the other computer.
- **Paused** (sharing off) on the receiving side: the request is ignored.
- **Raising it:** the engine sets a named event; the LocalKVM service, which made the event when
  it started the engine, calls `SendSAS(FALSE)`. Only SYSTEM can reach the event.
- **Policy:** `SendSAS` needs `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\
  SoftwareSASGeneration` to allow services (bit 1). The installer sets the bit, keeping the
  others, and remembers that it did. The uninstaller clears it only if the installer set it.
- **Protocol:** new message `Msg::SecureAttention`, appended last. Version 11; v10 and v11 do not
  connect, so both computers are updated.

## Security

The policy lets any service on the PC raise the Ctrl+Alt+Del screen. A service already runs
with high rights. The paired peer can raise the screen; it can already type and click.

## Approaches

1. **Detect the keys on Windows.** No protocol change, nothing to learn, but a four-key press
   on a MacBook.
2. **Tray menu item.** Easy to find, needs a new message (v11).

The user chose both (2026-12-24).

## Left to the builder

Whether Windows accepts `SendSAS(FALSE)` from the service for the console session can only be
confirmed on a real PC.
