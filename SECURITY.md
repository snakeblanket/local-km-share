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

## Verifying a download

Release files carry a build provenance attestation. To check that a file was built by this
repository's release workflow:

```bash
gh attestation verify LocalKVM-<version>.dmg --repo snakeblanket/local-km-share
```

`SHA256SUMS` on each release lists the SHA-256 of every file.
