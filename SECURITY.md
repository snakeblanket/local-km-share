# Security policy

LocalKVM pairs devices with a one-time code and encrypts everything it sends between them,
so a flaw in pairing or in the encryption matters. Please report it privately.

## Reporting a vulnerability

Use [Report a vulnerability](https://github.com/snakeblanket/local-km-share/security/advisories/new)
on the Security tab. Only you and the maintainer can see the report. Please do not open a
public issue or pull request for it.

Include the version, what you did, and what happened. A way to reproduce it helps most.

## Supported versions

Only the latest release gets fixes.

## Windows service mode

The installer registers a service that runs the engine as SYSTEM, so that admin windows, UAC
prompts and the lock screen can be controlled. It is on by default and can be turned off in
Settings > General. These risks remain and are accepted:

- **Network data is parsed by a SYSTEM process.** A flaw in the handshake or pairing code,
  which an unpaired computer can reach, could give away the whole PC.
- **Malware in your session can target the named pipes.** The app and the engine check the
  program on the other end, which raises the bar but does not stop code injected into your own
  processes.
- **Settings are yours to write.** A program running with your rights can edit
  `%APPDATA%\local-kvm`, add its own computer as the paired one, and then control admin windows
  and UAC prompts over the network. Pipe checks and impersonation do not prevent this.

So that the service can send Ctrl+Alt+Del, the installer sets bit 1 of the
`SoftwareSASGeneration` policy, which lets every service on the PC raise that screen. A service
already runs with high rights. The paired computer can raise the screen too, as it can already
type and click. Uninstalling clears the bit if the installer set it.

An unsigned SYSTEM service may also be flagged by antivirus software.

## Verifying a download

Release files carry a build provenance attestation. To check that a file was built by this
repository's release workflow:

```bash
gh attestation verify LocalKVM-<version>.dmg --repo snakeblanket/local-km-share
```

`SHA256SUMS` on each release lists the SHA-256 of every file.
