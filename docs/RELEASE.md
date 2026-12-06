# Release guide

How to build and publish a new version of LocalKVM. Everything needed to go from start to finish is in this document.

## Fixed values

The signing identity, team ID and notarization Apple ID are not kept in this repository. On the release Mac they live in `scripts/release.local.env` (ignored by git), which `bundle-macos.sh` reads:

```sh
: "${SIGN_IDENTITY:=Developer ID Application: <Company> (<TEAM_ID>)}"
: "${NOTARY_PROFILE:=lkvm-notary}"
```

| Item | Value |
|---|---|
| Signing certificate | `Developer ID Application: <Company> (<TEAM_ID>)`, see `scripts/release.local.env` |
| Notary profile name | `lkvm-notary` |
| Bundle ID | `kr.bainble.lkvm` (**never change it**: a new ID resets every user's Accessibility/Input Monitoring permissions) |

## Releasing a new version (on a Mac that is already set up)

1. Raise `version` in `Cargo.toml` (for example `0.1.0` → `0.2.0`). Use only digits and dots (no `0.2.0-beta` style suffixes).
2. Run, from the project folder:

   ```bash
   ./scripts/bundle-macos.sh
   ```

   It signs and notarizes with the values in `scripts/release.local.env`. Without that file (and without `SIGN_IDENTITY` in the environment) it makes an ad-hoc build that is not fit for release.

   The build and two Apple notarizations (the app, then the DMG) take a few minutes. If the keychain asks to use the private key, enter your Mac login password and click **Always Allow**.
3. It succeeded if the last line is:

   ```
   notarized: ready to distribute
   ```

   If it prints something else or stops with an error, see [Troubleshooting](#troubleshooting).
4. The result is `dist/LocalKVM-<version>.dmg`.
5. Commit the version change and tag it (also add a `protocol-vN` tag if the protocol version changed), then push both:

   ```bash
   git tag -a v0.2.0 -m "LocalKVM 0.2.0"
   git push origin main v0.2.0
   ```

   Pushing the tag starts the **Release (Windows)** workflow. It builds the Windows app and installer on GitHub and attaches them to the release of that tag, creating a draft release if there is none ([Windows build](#windows-build)).
6. When the workflow has finished, attach the DMG, write the notes and publish:

   ```bash
   gh release upload v0.2.0 dist/LocalKVM-0.2.0.dmg
   gh release edit v0.2.0 --notes-file notes.md --draft=false
   ```

   Publishing starts the **Release checksums** workflow, which attaches `SHA256SUMS` with the SHA-256 of every file of the release. If a file is replaced after publishing, run it again by hand (Actions > Release checksums > Run workflow).

### Checks before publishing (optional)

```bash
spctl -a -vv dist/LocalKVM.app
```

```bash
xcrun stapler validate dist/LocalKVM-0.2.0.dmg
```

The first must print `accepted` and `source=Notarized Developer ID`, the second `The validate action worked!` (use the current version in the file name).

## One-time setup (releasing from a new Mac)

### 1. Tools

- Xcode (or the Command Line Tools)
- Rust: install it with <https://rustup.rs>, then add the Intel target:

  ```bash
  rustup target add x86_64-apple-darwin
  ```

### 2. Signing certificate

The issued certificate (`.cer`) is kept outside the repository (on the release Mac in `certs/`, ignored by git). It holds only public information and **no private key, so it cannot sign anything by itself.** The private key exists only in the login keychain of the Mac where the certificate was first issued. To release from another Mac, export the certificate together with its private key as a `.p12` from that Mac.

1. On the Mac that has the certificate, open **Keychain Access** and find the `Developer ID Application: <Company>` certificate (expanding it must show the private key underneath).
2. Right-click > **Export** > save as `.p12` and set a password.
3. On the new Mac, double-click the `.p12` file to add it to the login keychain.
4. Check it. The `Developer ID Application: <Company> (<TEAM_ID>)` identity must appear in the list:

   ```bash
   security find-identity -v -p codesigning
   ```

Back up the `.p12` somewhere safe, such as the company's secrets store. If it is lost, a new certificate has to be issued. Never commit it.

### 3. Notarization credentials

```bash
xcrun notarytool store-credentials lkvm-notary --team-id <TEAM_ID>
```

- At `Developer Apple ID:` enter the team's notarization Apple ID.
- The password is an **app-specific password**, not the Apple ID login password. Create one at <https://account.apple.com> > Sign-In and Security > App-Specific Passwords.
- It is done when it prints `Credentials saved to Keychain.`

## Renewing or reissuing the certificate

Only the team's **Account Holder** can create a Developer ID certificate. Trying from Xcode with any other account fails with "This operation can only be performed by the Account Holder".

1. On the Mac that will release, create a certificate signing request (CSR): **Keychain Access** > menu **Keychain Access** > **Certificate Assistant** > **Request a Certificate From a Certificate Authority…** > enter the email, choose "Saved to disk". The private key is created in that Mac's keychain at this point.
2. The Account Holder goes to <https://developer.apple.com/account/resources/certificates> > **+** > **Developer ID Application** (G2 Sub-CA) > uploads the CSR > downloads the `.cer`.
3. On the releasing Mac, double-click the `.cer` to install it and check with `security find-identity -v -p codesigning`.

A new certificate for the same team keeps the same `SIGN_IDENTITY` string, so `scripts/release.local.env` does not change.

## DMG window design

The window shown when the DMG is opened (background, icon positions) comes from the files in `assets/dmg/`. `bundle-macos.sh` puts them into the DMG through `scripts/make-dmg.sh`, without using Finder.

- **To change only the background picture:** edit `scripts/make-dmg-background.swift`, then run `swift scripts/make-dmg-background.swift`.
- **To change icon positions or the window size:** edit the values at the top of `scripts/make-dmg-layout.sh` (keep them in line with the spots in the background picture), then run `./scripts/make-dmg-layout.sh dist/LocalKVM.app`. The first run asks to allow automation of Finder. Commit the new `assets/dmg/DS_Store` it saves.
- Keep the volume name `Local KVM`, the app name `LocalKVM.app` and the path `.background/background.tiff`: the saved layout refers to them.

## Windows build

The **Release (Windows)** workflow (`.github/workflows/release.yml`) runs on every `v*` tag. It can also be started by hand for an existing tag (Actions > Release (Windows) > Run workflow). It produces:

- `LocalKVM-<version>-windows-x64-setup.exe`: the installer. It is a per-user install into `%LOCALAPPDATA%\Programs\Local KVM`, with a Start menu shortcut and an uninstaller, and needs no administrator rights.
- `LocalKVM-<version>-windows-x64.exe`: the same app as a single portable exe.

The CI workflow builds both on every push to `main` too (download them from the run's **windows** artifact) without publishing anything. The packaging itself is `scripts/windows-package.ps1` (Inno Setup script: `installer/windows/LocalKVM.iss`).

### Code signing (optional)

Unsigned files make SmartScreen warn on first run (**More info** > **Run anyway**). To sign them, buy a code-signing certificate, export it with its private key as a `.pfx`, and add two repository secrets (Settings > Secrets and variables > Actions):

- `WINDOWS_CERT_PFX_BASE64`: the `.pfx` file, base64 (`base64 -i cert.pfx | pbcopy` on a Mac)
- `WINDOWS_CERT_PASSWORD`: its password

The release workflow then signs the app and the installer with signtool and a timestamp. A cloud signing service whose key cannot be exported (for example Azure Trusted Signing) needs a different signing step in `windows-package.ps1`.

### Cross build on a Mac (for testing)

```bash
./scripts/build-windows.sh
```

Builds `dist/windows/local-kvm.exe` with MinGW (once: `brew install mingw-w64` and `rustup target add x86_64-pc-windows-gnu`). Release files come from the workflow instead.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `missing Rust target x86_64-apple-darwin` | Run `rustup target add x86_64-apple-darwin` |
| `rustup: command not found` | Install Rust with rustup (<https://rustup.rs>) |
| `... : no identity found` | The signing certificate is not in the keychain. See [Signing certificate](#2-signing-certificate). Also check the `SIGN_IDENTITY` string in `scripts/release.local.env` for typos |
| `errSecInternalComponent` | The keychain blocked use of the private key. Run the command directly in the Terminal app and click **Always Allow** in the prompt, or unlock the keychain |
| `notarization of ... failed` | The script prints Apple's notarization log and stops. Check the `issues` entries in the log. No DMG is left in `dist/` in this case |
| `HTTP status code: 403 ... team ID` | The team ID was wrong when the notarization credentials were saved. Save them again with the right `--team-id` |
| `WARNING: signed, NOT notarized` | No `NOTARY_PROFILE`. Do not distribute this DMG |
| `ad-hoc: local use only` | No `SIGN_IDENTITY` (missing `scripts/release.local.env`). This DMG works only on this Mac |
| Build fails for lack of disk space | Clear `target/` with `cargo clean` (removes build output only) |
