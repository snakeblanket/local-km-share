# Release guide

How to build and publish a new version of LocalKVM. Everything needed to go from start to finish is in this document.

## Fixed values

The signing identity, team ID and notarization Apple ID are not kept in this repository. On the release Mac they live in `scripts/release.local.env` (ignored by git), which `bundle-macos.sh` reads (the Release workflow uses its own secrets instead, see [Release automation](#release-automation-github)):

```sh
: "${SIGN_IDENTITY:=Developer ID Application: <Company> (<TEAM_ID>)}"
: "${NOTARY_PROFILE:=lkvm-notary}"
```

| Item | Value |
|---|---|
| Signing certificate | `Developer ID Application: <Company> (<TEAM_ID>)`, see `scripts/release.local.env` |
| Notary profile name | `lkvm-notary` |
| Bundle ID | `kr.bainble.lkvm` (**never change it**: a new ID resets every user's Accessibility/Input Monitoring permissions) |

## Releasing a new version

Releases are built on GitHub: pushing a version tag starts the **Release** workflow (`.github/workflows/release.yml`), which builds, signs and notarizes the macOS DMG, builds the Windows app and installer, and attaches them all to a draft release of that tag. It needs the secrets in [Release automation](#release-automation-github) once.

1. Raise `version` in `Cargo.toml` (for example `0.2.0` → `0.3.0`). Use only digits and dots (no `0.3.0-beta` style suffixes). `main` is protected, so make the change in a pull request and merge it once CI passes.
2. Tag the merged commit on `main` (also add a `protocol-vN` tag if the protocol version changed) and push the tag:

   ```bash
   git switch main && git pull
   git tag -a v0.3.0 -m "LocalKVM 0.3.0"
   git push origin v0.3.0
   ```

3. Wait for the **Release** workflow (Actions tab, about 15 minutes; Apple's notarization takes most of it). The draft release then holds `LocalKVM-<version>.dmg`, `LocalKVM-<version>-windows-x64-setup.exe` and `LocalKVM-<version>-windows-x64.exe`, and the `.sig` files of the first two (see [Update signing](#update-signing-for-the-apps-self-update)).
4. The draft already has notes generated from the merged pull requests, grouped by label (`.github/release.yml`). Edit them in the draft on GitHub, or replace them, then publish:

   ```bash
   gh release edit v0.3.0 --notes-file notes.md --draft=false
   ```

   Publishing starts the **Release checksums** workflow, which attaches `SHA256SUMS` with the SHA-256 of every file of the release. If a file is replaced after publishing, run it again by hand (Actions > Release checksums > Run workflow).

Each file also gets a signed build provenance attestation. Anyone can check one with `gh attestation verify <file> --repo snakeblanket/local-km-share`.

Creating, moving or deleting a `v*` tag is limited to repository admins by a ruleset (Settings > Rules > Rulesets > "Protect release tags"), because a `v*` tag is what lets the workflow use the signing secrets.

If a job fails, fix the cause and run the workflow again for the same tag (Actions > Release > Run workflow, with the tag); files already uploaded are replaced.

### Building the DMG on a Mac instead

The workflow is not required: on a Mac set up as in [One-time setup](#one-time-setup-releasing-from-a-new-mac), run from the project folder:

```bash
./scripts/bundle-macos.sh
```

It signs and notarizes with the values in `scripts/release.local.env`. Without that file (and without `SIGN_IDENTITY` in the environment) it makes an ad-hoc build that is not fit for release. The build and two Apple notarizations (the app, then the DMG) take a few minutes. If the keychain asks to use the private key, enter your Mac login password and click **Always Allow**.

It succeeded if the last line is `notarized: ready to distribute` (otherwise see [Troubleshooting](#troubleshooting)). The result is `dist/LocalKVM-<version>.dmg`; attach it with `gh release upload v0.3.0 dist/LocalKVM-0.3.0.dmg --clobber`.

### Checks before publishing (optional)

Download the DMG from the draft release, open it, then:

```bash
spctl -a -vv /Volumes/Local\ KVM/LocalKVM.app
```

```bash
xcrun stapler validate LocalKVM-0.3.0.dmg
```

The first must print `accepted` and `source=Notarized Developer ID`, the second `The validate action worked!` (use the current version in the file name). The workflow runs the same checks before uploading.

## Release automation (GitHub)

The macOS job of the **Release** workflow signs with the Developer ID certificate and notarizes with an App Store Connect API key. Both are stored as secrets of the repository's `release` environment, which only runs from `v*` tags and `main` may use (Settings > Environments > release). Secrets are never shown in logs or to pull requests from forks. The job puts the certificate in a temporary keychain and deletes it at the end.

Keep a copy of the `.p12`, its password and the `.p8` outside GitHub as well (a password manager or the company's secrets store): GitHub secrets cannot be read back.

### 1. Export the certificate

On the Mac that has the certificate (see [Signing certificate](#2-signing-certificate)): **Keychain Access** > `Developer ID Application: <Company>` (expand it: the private key must be underneath) > right-click > **Export** > save as `DeveloperID.p12` with a strong password.

### 2. Create the notarization API key

At <https://appstoreconnect.apple.com/access/integrations/api> (needs the Account Holder or an Admin): **Team Keys** > **+** > name `LocalKVM notarization`, access **Developer** > **Generate**. Download the `AuthKey_<KEYID>.p8` (it can be downloaded only once) and note the **Key ID** and the **Issuer ID** shown above the list.

### 3. Add the secrets

From the project folder, with the files in the current folder (each command reads the value from a file or asks for it, so nothing ends up in the shell history):

```bash
base64 -i DeveloperID.p12 | gh secret set MACOS_CERT_P12_BASE64 --env release
gh secret set MACOS_CERT_PASSWORD --env release
gh secret set MACOS_NOTARY_KEY --env release < AuthKey_<KEYID>.p8
gh secret set MACOS_NOTARY_KEY_ID --env release
gh secret set MACOS_NOTARY_ISSUER --env release
```

| Secret | Value |
|---|---|
| `MACOS_CERT_P12_BASE64` | the `.p12` file, base64 |
| `MACOS_CERT_PASSWORD` | the `.p12` password |
| `MACOS_NOTARY_KEY` | the contents of the `.p8` file |
| `MACOS_NOTARY_KEY_ID` | the API key's Key ID |
| `MACOS_NOTARY_ISSUER` | the Issuer ID |

To test the setup without a new version, run the workflow by hand with the tag left empty (Actions > Release > Run workflow, branch `main`). This trial run builds, signs and notarizes `main` and keeps the files as the run's artifacts (**macos**, **windows**) without touching any release. A tag built before this workflow existed cannot be rebuilt by it: its `bundle-macos.sh` does not know the API key.

The same API key also works on a Mac: set `NOTARY_KEY` (path to the `.p8`), `NOTARY_KEY_ID` and `NOTARY_ISSUER` instead of `NOTARY_PROFILE`.

If the certificate is renewed, export and upload the new `.p12` (step 1 and the first two secrets). If the API key leaks, revoke it in App Store Connect and repeat step 2.

## Update signing (for the app's self-update)

The app downloads a newer release by itself only when the files are signed with the project's update key (Ed25519), whose public half is built into the app (`src/gui/update_key.hex`). The private half is the secret `UPDATE_SIGNING_KEY` of the `release` environment. After the DMG and the Windows files are built, the **Sign update files** job takes the DMG and the `-setup.exe` that this run built (not the copies on the release), signs them with `tools/update-sign` (a small crate of its own, so the key is never in the environment of a big build), checks that the release holds exactly those files, and uploads `<file>.sig` next to them. It then checks the signatures against the public key. Without the secret the job only warns, and the release works as before: users install it from the release page.

One-time setup, on your own Mac (the private key never enters the repository):

```sh
cargo run --manifest-path tools/update-sign/Cargo.toml -- keygen ~/.local-kvm-update.key   # prints the public key
gh secret set UPDATE_SIGNING_KEY --env release < ~/.local-kvm-update.key
```

Put the printed public key (64 hex digits, one line) in `src/gui/update_key.hex` and release a version; that version and the ones after it can be installed by the app. Keep a copy of the key file somewhere safe and then remove it from the Mac. Also consider adding required reviewers to the `release` environment (Settings > Environments > release), so that a pushed tag alone cannot get files signed. A new key means a new release of the app first (apps hold the old public key and refuse files signed with the new one), so replace the key only if it leaks, and tell users to install that version by hand.

Check a file by hand: `cargo run --manifest-path tools/update-sign/Cargo.toml -- verify <public-key-hex> LocalKVM-<version>.dmg` (with `LocalKVM-<version>.dmg.sig` next to it).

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

The Windows job of the **Release** workflow produces:

- `LocalKVM-<version>-windows-x64-setup.exe`: the installer. It is a machine-wide install into `Program Files\Local KVM`, with the LocalKVM service, a firewall rule, a Start menu shortcut and an uninstaller, and needs administrator rights.
- `LocalKVM-<version>-windows-x64.exe`: the same app as a single portable exe.

**Updating from the app** asks for elevation (UAC). From 0.7.0 the prompt has to be approved at the Windows PC itself: that one update runs 0.7.0's code, which quits the app (and so the remote control) before the prompt appears. Later versions keep running until setup is allowed, so the prompt can be answered from the other computer. Say so in the notes of the first release after 0.7.0.

The CI workflow builds both on every push to `main` too (download them from the run's **windows** artifact) without publishing anything. The packaging itself is `scripts/windows-package.ps1` (Inno Setup script: `installer/windows/LocalKVM.iss`).

### Code signing (optional)

Unsigned files make SmartScreen warn on first run (**More info** > **Run anyway**). To sign them, buy a code-signing certificate, export it with its private key as a `.pfx`, and add two repository secrets (Settings > Secrets and variables > Actions):

- `WINDOWS_CERT_PFX_BASE64`: the `.pfx` file, base64 (`base64 -i cert.pfx | pbcopy` on a Mac)
- `WINDOWS_CERT_PASSWORD`: its password

The Release workflow then signs the app and the installer with signtool and a timestamp. A cloud signing service whose key cannot be exported (for example Azure Trusted Signing) needs a different signing step in `windows-package.ps1`.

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
