# macOS Setup

SMU builds a normal macOS app bundle without an App Store sandbox. Rust macOS releases are ad-hoc-signed without a developer certificate or notarization. They have no stable signing identity, so macOS privacy permissions may need reapproval after updates.

## Build

Install the Xcode Command Line Tools:

```bash
xcode-select --install
```

Build a native Release app bundle:

```bash
cmake --preset macos-release
cmake --build --preset macos-release --target spencer_macro_utilities
open out/build/macos-release/Spencer-Macro-Utilities.app
```

The direct build uses the filesystem-safe `Spencer-Macro-Utilities.app` name. Public packages stage the user-facing bundle as `Spencer Macro Utilities.app`.

Build the single universal Intel and Apple Silicon release package:

```bash
bash scripts/package_macos.sh
```

The package script configures `macos-universal-release`, builds the `spencer_macro_utilities` target, checks that its executable contains both `arm64` and `x86_64` slices with `lipo`, verifies bundled runtime assets, then stages the public `Spencer Macro Utilities.app` bundle plus a zip and (when `hdiutil` is available) a dmg.
The dmg contains `Spencer Macro Utilities.app`, an `Applications` link, and a centered drag-to-install arrow. If Finder cannot apply the required DMG layout, packaging fails instead of publishing an unlaid-out image.

## Permissions

SMU cannot grant macOS privacy permissions itself. Use the in-app macOS permission setup screen and approve the app in System Settings.

- Accessibility is required to send global keyboard and mouse input created by macros.
- Screen Recording is required for Lua `getPixelColor()` and `getPixelRect()` display reads.
- Automation and Apple Events are not used by this backend.

SMU requests Accessibility once at startup if needed. macOS registers SMU in Accessibility; choose Open System Settings in its dialog and enable SMU. The in-app settings button can reopen the pane without requesting another native dialog. After granting Accessibility, SMU automatically rechecks it every 500 ms and starts macro input without a restart. Screen Recording is not requested at startup: the first script pixel read requests it if needed. After approving Screen Recording, quit and reopen SMU, then rerun the script.

If Accessibility is missing even though System Settings shows an enabled old SMU entry, click Reset Accessibility Entry in the setup screen. SMU resets only its Accessibility entry, then you can approve the current app again. For stale Screen Recording permissions, repair the app entry in System Settings and restart SMU before running a pixel-reading script.

## Installing GitHub Releases

Because releases are not Apple Developer ID signed or notarized, macOS will warn on first launch.

1. Download the universal macOS zip or dmg from GitHub Releases.
2. Drag `Spencer Macro Utilities.app` to Applications.
3. Eject the dmg if you used it, then try to open `Spencer Macro Utilities.app` from Applications.
4. Open System Settings > Privacy & Security and choose Open Anyway for SMU.
5. Grant Accessibility from the in-app setup flow.
6. SMU will continue automatically; grant Screen Recording only if a script needs pixel reads, then restart SMU.

SMU refuses to start macro execution from a read-only mounted dmg or from macOS App Translocation and shows install guidance instead. A normal writable app copy on an external volume is not rejected by this install-location check.

Do not disable Gatekeeper globally. If quarantine gets stuck after the Open Anyway flow, use this targeted fallback:

```bash
xattr -dr com.apple.quarantine "/Applications/Spencer Macro Utilities.app"
```

## Settings

macOS builds save user settings under `~/Library/Application Support/Spencer Macro Utilities/SMCSettings.json`. The app does not write settings into the `.app` bundle or a mounted dmg.

## Packaging And Signing

Local builds are signed by default so the app bundle has a complete macOS identity and sealed resources. The default identity is `-`, which means ad-hoc signing:

```bash
bash scripts/package_macos.sh
```

Ad-hoc signing is enough for packaging validation, but macOS TCC can bind privacy permissions to the changing code hash. If you rebuild or update from ad-hoc artifacts, Accessibility and Screen Recording may need to be reset and re-approved even when System Settings still shows an enabled stale SMU entry.

The Rust release path uses **no signing certificate** and builds a universal `.app`, ZIP,
and DMG through:

```bash
SMU_MACOS_SIGN_IDENTITY=- bash scripts/package_rust_macos_release.sh
```

The Rust release DMG uses a headless layout unless `SMU_MACOS_DMG_LAYOUT=finder` is
explicitly selected for a desktop session. It contains the app and an Applications
shortcut. Automatic installation is deliberately unavailable without certificate-backed
publisher continuity; obtain newer builds manually from GitHub.

The older `scripts/package_macos.sh` still builds the C++ compatibility application.
The former stable self-signed certificate helper is retained for reference, but the
Rust release workflow does not import or require any certificate secrets.

For stable local permission testing with another local certificate:

```bash
cmake --preset macos-release -DSMU_MACOS_SIGN_IDENTITY="Apple Development: ..."
SMU_MACOS_SIGN_IDENTITY="Apple Development: ..." bash scripts/package_macos.sh
```

Developer ID signing, notarization, and stapling are optional if a maintainer later has an Apple Developer account:

```bash
export DEVELOPER_ID_APPLICATION="Developer ID Application: ..."
export APPLE_ID="..."
export APPLE_TEAM_ID="..."
export APPLE_APP_SPECIFIC_PASSWORD="..."
bash scripts/sign_notarize_macos.sh "out/build/macos-universal-release/package-macos/Spencer Macro Utilities.app"
```

`scripts/sign_notarize_macos.sh` accepts the staged app path as its first argument and also accepts `NOTARYTOOL_KEYCHAIN_PROFILE` instead of the Apple ID password variables. Passing the branded staged path keeps Developer ID signing, notarization, stapling, zip creation, and DMG recreation on the public bundle. This is not required for normal GitHub releases.

Use `docs/macos_unsigned_release_notes.md` as the macOS section of each GitHub release note.

## Current Limits

- macOS lagswitch support is intentionally unavailable.
- Screen pixel reads fail with a clear error until macOS reports Screen Recording permission for the app.
- macOS auto-update can replace a writable installed `.app` bundle from the universal zip release asset. Copies launched from a read-only dmg or App Translocation are blocked before normal app or macro execution; install the app first.
