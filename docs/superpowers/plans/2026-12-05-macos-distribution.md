# macOS Distribution Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `scripts/bundle-macos.sh` produces a universal, Developer ID–signed, notarized and stapled `dist/LocalKVM-<version>.dmg`, falling back to today's ad-hoc local build when no credentials are given.

**Architecture:** One POSIX `sh` script, extended in place. Credentials come from environment variables; every stage that needs them is skipped (with a printed notice) when they are absent.

**Tech Stack:** cargo/rustup, `lipo`, `codesign`, `xcrun notarytool`, `xcrun stapler`, `hdiutil`, `/usr/libexec/PlistBuddy`.

**Spec:** `docs/superpowers/specs/2026-12-05-macos-distribution-design.md`

## Global Constraints

- Targets: `aarch64-apple-darwin` + `x86_64-apple-darwin`, merged with `lipo`.
- `LSMinimumSystemVersion` stays `11.0`; `CFBundleExecutable` stays `local-kvm`; app name `LocalKVM.app`, display name `Local KVM`.
- Env vars: `BUNDLE_ID` (default `kr.bainble.lkvm`), `SIGN_IDENTITY` (e.g. `Developer ID Application: Name (TEAMID)`), `NOTARY_PROFILE` (notarytool keychain profile name).
- Developer ID signing uses `--options runtime --timestamp`; no entitlements file.
- Version = `version` in `Cargo.toml` → `CFBundleShortVersionString` and the DMG file name.
- No new crate or Homebrew dependencies.

## Review Focus

1. `x86_64-apple-darwin` target not installed → script stops before building with a message naming `rustup target add x86_64-apple-darwin`.
2. `SIGN_IDENTITY` set but `NOTARY_PROFILE` missing → app and DMG are Developer ID–signed, notarization skipped, final line warns the DMG is not ready for distribution.
3. Notarization rejected → script prints `notarytool log` for the submission and exits non-zero (no stapled-looking output left as success).
4. Running twice → old `dist/LocalKVM.app` and the same-version DMG are replaced, not nested or failing on "file exists".
5. `SIGN_IDENTITY` names a certificate that is not in the keychain → fails at the first `codesign` with codesign's error, exit non-zero (`set -e`).

---

### Task 1: Universal app bundle with version and bundle ID

**Files:**
- Modify: `scripts/bundle-macos.sh`

**Interfaces:**
- Produces: `dist/LocalKVM.app` (universal), shell variables `VERSION`, `APP`, `BUNDLE_ID` used by Task 2 in the same script.

- [ ] **Step 1:** Add target check: if `rustup target list --installed` lacks `x86_64-apple-darwin`, print `run: rustup target add x86_64-apple-darwin` and `exit 1`.
- [ ] **Step 2:** Build `cargo build --release --target aarch64-apple-darwin` and `--target x86_64-apple-darwin`; `lipo -create` both `target/<triple>/release/local-kvm` into `$APP/Contents/MacOS/local-kvm`.
- [ ] **Step 3:** Read `VERSION` from the first `^version = "..."` line of `Cargo.toml`; write it to `CFBundleShortVersionString` and `CFBundleVersion`; write `$BUNDLE_ID` to `CFBundleIdentifier`.
- [ ] **Step 4:** Keep ad-hoc signing (`codesign --force --sign -`) when `SIGN_IDENTITY` is empty.
- [ ] **Step 5: Verify**

Run: `rustup target add x86_64-apple-darwin && ./scripts/bundle-macos.sh && lipo -archs dist/LocalKVM.app/Contents/MacOS/local-kvm && /usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' dist/LocalKVM.app/Contents/Info.plist && codesign --verify --strict dist/LocalKVM.app`
Expected: `x86_64 arm64`, `0.1.0`, no codesign error. Then `dist/LocalKVM.app/Contents/MacOS/local-kvm --help` prints usage. Run the script a second time: succeeds (Review Focus 4).

- [ ] **Step 6: Commit** `git add scripts/bundle-macos.sh && git commit -m "build: universal macOS app with version from Cargo.toml"`

### Task 2: Developer ID signing, notarization, DMG

**Files:**
- Modify: `scripts/bundle-macos.sh`

**Interfaces:**
- Consumes: `VERSION`, `APP`, `BUNDLE_ID` from Task 1.
- Produces: `dist/LocalKVM-$VERSION.dmg`.

- [ ] **Step 1:** With `SIGN_IDENTITY`: `codesign --force --options runtime --timestamp --sign "$SIGN_IDENTITY" "$APP"`.
- [ ] **Step 2:** With `NOTARY_PROFILE` too: `ditto -c -k --keepParent` the app to a temp zip, `xcrun notarytool submit <zip> --keychain-profile "$NOTARY_PROFILE" --wait --output-format json`; if status is not `Accepted`, run `notarytool log <id>` and `exit 1`; else `xcrun stapler staple "$APP"`.
- [ ] **Step 3:** DMG: staging dir with the app and an `Applications -> /Applications` symlink; `hdiutil create -volname "Local KVM" -srcfolder <staging> -ov -format UDZO dist/LocalKVM-$VERSION.dmg`.
- [ ] **Step 4:** With `SIGN_IDENTITY`: sign the DMG (`codesign --timestamp --sign`); with `NOTARY_PROFILE`: notarize the DMG the same way as Step 2 and `stapler staple` it.
- [ ] **Step 5:** Final summary line: `notarized` / `signed, NOT notarized: not ready to distribute` / `ad-hoc: local use only`.
- [ ] **Step 6: Verify without credentials**

Run: `./scripts/bundle-macos.sh && hdiutil verify dist/LocalKVM-0.1.0.dmg`
Expected: checksum valid; summary says `ad-hoc: local use only`.

- [ ] **Step 7: Verify with credentials** (needs the user's Developer ID cert and notary profile)

Run: `SIGN_IDENTITY="Developer ID Application: …" NOTARY_PROFILE=… ./scripts/bundle-macos.sh && spctl -a -vv dist/LocalKVM.app && spctl -a -t open --context context:primary-signature -vv dist/LocalKVM-0.1.0.dmg && xcrun stapler validate dist/LocalKVM-0.1.0.dmg`
Expected: `source=Notarized Developer ID` for both, `The validate action worked!`. Also run with only `SIGN_IDENTITY` and check the Review Focus 2 warning.

- [ ] **Step 8: Commit** `git commit -am "build: Developer ID signing, notarization and DMG for macOS"`

### Task 3: README install and release instructions

**Files:**
- Modify: `README.md`

- [ ] **Step 1:** User section: open DMG → drag to Applications → first launch → grant Accessibility and Input Monitoring; Windows: SmartScreen "추가 정보 → 실행".
- [ ] **Step 2:** Maintainer section: one-time `xcrun notarytool store-credentials <profile>`; release command with the three env vars; note that `BUNDLE_ID` must not change after the first release.
- [ ] **Step 3:** Remove the README sentence that says rebuilding changes the ad-hoc signature and resets permissions, or limit it to ad-hoc builds.
- [ ] **Step 4: Commit** `git commit -am "docs: install and release instructions"`
