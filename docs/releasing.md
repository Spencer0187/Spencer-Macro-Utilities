# Releasing Spencer Macro Utilities

SMU keeps its version in the repository-root `version` file. The application, Windows resources, Linux packages, update metadata, and GitHub release names all read from that source.

## One-time repository setup

Configure these GitHub Actions secrets:

| Secret | Purpose |
| --- | --- |
| `SIGNPATH_API_TOKEN` | Submit the Windows executable to SignPath |
| `SIGNPATH_ORGANIZATION_ID` | Select the SignPath organization |
| `SIGNPATH_PROJECT_SLUG` | Select the SMU SignPath project |
| `SIGNPATH_SIGNING_POLICY` | Select the release signing policy |

Configure two SignPath artifact configurations in the existing SMU project:

| Slug | Configuration |
| --- | --- |
| `rust-windows-bundle` | `scripts/signpath/rust-windows-bundle.xml` |
| `rust-windows-installer` | `scripts/signpath/rust-windows-installer.xml` |

The existing signing credentials/policy are reused. Configure and approve both
artifact definitions and their PE metadata restrictions in SignPath before the
first signed build. The first request signs the two SMU runtime EXEs. The
second signs the SMU-owned Rust launcher embedding that signed runtime.
No upstream DLL or driver is submitted for re-signing. All three SMU-owned
EXEs must have valid Authenticode signatures under the same signer.

### Test-signing smoke build

Download the public self-signed X.509 certificate assigned to the SignPath
`test-signing` policy. Export it in binary DER format (not a private-key
PFX) and set the repository Actions variable
`SIGNPATH_TEST_CERTIFICATE_BASE64` to its base64 encoding.

Run **Build SMU Packages** with `release_mode=false` and
`test_signing=true`. This runs only the Windows packaging job and uses
the same two artifact configurations and launcher verification as production,
but explicitly selects the test signing policy and trusts the supplied public
certificate only on the disposable GitHub-hosted runner. The returned
signatures must match that certificate. Test artifacts are prefixed
`TEST-` and must not be distributed to users. The two signing modes
are mutually exclusive.


The production Rust macOS ZIP and DMG are **ad-hoc-signed without a certificate**, via
`scripts/package_rust_macos_release.sh`. They are not Apple Developer ID signed or notarized.
Ad-hoc signing seals the app contents but provides no persistent publisher certificate;
macOS users must update manually, and Accessibility/Screen Recording permissions may need
reapproval after replacing the app. The macOS updater's automatic apply capability stays
intentionally disabled; do not bypass the certificate-backed signer check.

On a Mac with Rust 1.98.0 and both Apple targets installed, validate locally:

```bash
SMU_MACOS_SIGN_IDENTITY=- bash scripts/package_rust_macos_release.sh
```

The Rust macOS release uses a headless, plain drag-to-Applications DMG by default.
Set `SMU_MACOS_DMG_LAYOUT=finder` when a logged-in Finder desktop is available and
custom window decoration is desired. The legacy C++ build and its original Finder DMG
script remain available for comparison.

## Rust Windows validation history

The full Rust Windows x64 application now builds on a private, isolated GitHub Actions
`windows-latest` MSVC runner. The first all-green run was
[`41221449971`](https://github.com/Spencer0187/smu-rust-windows-ci/actions/runs/41221449971):
strict Rust 1.98.0 Clippy, runtime staging and PE version checks, unsigned ZIP and
SHA-256 manifest, then all 271 native Windows application/updater/helper tests.
The unsigned bundle is available in that run's private, short-retention artifact.
No code was pushed to the public/production repository.

The SignPath candidate `scripts/signpath/rust-windows-bundle.xml` covers only the
project-owned Rust app and update helper, as required by SignPath Foundation's
[OSS signing conditions](https://signpath.org/terms.html). It deliberately omits
upstream `SDL3.dll`, `SMCWinDivert.dll`, and both `SMCWinDivert64.sys` and
byte-identical `WinDivert64.sys` (required by the vendor DLL). The updater
now requires both upstream DLLs to be byte-for-byte identical to installed
versions (SHA-256), checks both project EXE signers, and preserves WinDivert's
separate kernel-driver signer. New upstream DLL versions therefore require a
manual update. Windows auto-apply remains disabled until native update,
trust and rollback acceptance. The production packaging workflow now builds
the Rust runtime and a signed installer; actual SignPath configuration approval
and a signed release-candidate run are still required.

## Prepare a release

1. Bump the version:

   ```bash
   python3 scripts/version.py --bump minor
   ```

   An exact version also works:

   ```bash
   python3 scripts/version.py 3.4.0
   ```

2. Run **Actions -> Build Draft Release**, then write the release notes directly in the generated GitHub draft before publishing it. The draft starts with a placeholder and a generated comparison link.

3. The pre-V3.3 migration bridge is retired. The historical
   `.github/autoupdaterurl` is left untouched for the C++ compatibility archive;
   it is no longer a supported upgrade endpoint.

4. Validate synchronized metadata and local tooling:

   ```bash
   python3 scripts/version.py --check
   python3 -m unittest discover -s tests -p 'test_*.py'
   (cd platform/linux/nethelper && go test -mod=vendor ./... && go vet -mod=vendor ./...)
   cmake -S . -B build/release-check -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=ON
   cmake --build build/release-check --parallel
   ctest --test-dir build/release-check --output-on-failure
   ```

5. Push the release commit, open **Actions -> Build Draft Release**, and run the workflow from that exact branch or commit.

## Windows migration from V3.3.x

V3.3.x selects Windows update assets by ZIP filename and tries to extract only
`suspend.exe`. The Rust runtime cannot be installed by that mechanism.

The first Rust Windows release uses a self-contained installer EXE and a
ZIP-format update bundle ending in `.smu`, not `.zip`. The other platform
archives retain their normal platform-specific ZIP names. V3.3.x therefore
finds no compatible Windows asset and displays **Open download page** in its
existing update notification. No bootstrap executable or one-time filename
migration is needed. V3.2.x and older are no longer supported for migration.

The signed versioned EXE is a native Rust self-installing launcher. It has no
wizard, progress dialog or external installer framework. It installs per user
under `%LOCALAPPDATA%\Programs\Spencer Macro Utilities`, registers a Start
Menu shortcut and Installed Apps entry, then opens the installed executable.
A matching version is relaunched without replacing files; a damaged runtime
is repaired from the embedded archive. A newer installed version prompts
before opening its launcher and is never silently downgraded. The installed
launcher copy also serves as the uninstaller. Active managed application
processes hold a shared lifetime lock; the user must close them before a
replacement or uninstall can proceed. The launcher does not force-kill an app
that might still own suspended processes or active network rules.

Profiles continue to live in `%LOCALAPPDATA%\Spencer Macro Utilities`.
Installation and uninstallation never replace or remove that configuration
directory. Users migrating from V3.3.x should close the old portable instance
first and may remove obsolete downloaded copies manually.

The release workflow builds the launcher with `SMU_LAUNCHER_PAYLOAD` pointing
at the exact signed update bundle, and sets `SMU_LAUNCHER_RELEASE=1` for
production. The second SignPath request signs `SMU-Launcher.exe`; the release
artifact is renamed to the ordinary versioned Windows filename only after
signature verification. The launcher checks its own Authenticode signature
and the signer continuity of the embedded app and helper on production
installs. No Velopack or Inno code is included.

## Modern updater contract

V3.4+ uses `update-manifest.json` as the authoritative automatic-update contract. The manifest is generated from the actual built artifacts and records the exact asset name, byte size, and SHA-256 digest for each supported automatic-update target.

The updater entries are:

- `windows-x64` -> `Spencer-Macro-Utilities-Windows.smu` (ZIP-format runtime bundle)
- `linux-x86_64` -> `Spencer-Macro-Utilities-V<version>-Linux.zip`
- `macos-universal` -> `Spencer-Macro-Utilities-V<version>-macOS.zip`

Direct Windows EXEs, DMGs, DEBs, RPMs, Nix outputs, and contributor-added release assets are not selected merely because they are attached to a release. V3.4+ clients use only the artifact named by the matching manifest entry and verify its size and SHA-256.

Contributors may attach additional release assets after publication without changing the V3.4+ updater contract. Do not replace or mutate an artifact already named in `update-manifest.json` without regenerating the manifest and treating the release as compromised/inconsistent until every hash matches again.

## What the workflow produces

The draft release contains six official files:
- `Spencer-Macro-Utilities-Windows.smu` — signed runtime executables, unchanged upstream libraries, driver aliases, assets, and notices in a ZIP-format update bundle.
- `Spencer-Macro-Utilities-V<version>-Windows.exe` — signed, self-contained, version-aware per-user installer/launcher.
- `Spencer-Macro-Utilities-V<version>-Linux.zip` — AppImage, Debian package, RPM, portable tarball, setup guide, notices, and checksums.
- `Spencer-Macro-Utilities-V<version>-macOS.zip` — macOS update ZIP.
- `Spencer-Macro-Utilities-V<version>-macOS.dmg` — human-facing installer image.
- `update-manifest.json` — authoritative updater mapping and hashes.

The caller creates or updates a draft GitHub release tagged `V<version>` with an inline placeholder and a comparison link to the previous published release. It never publishes the draft automatically.

## Before publishing

Verify all of the following:

- The exact expected asset set is present and non-empty.
- `update-manifest.json` parses, names the expected Windows/Linux/macOS updater assets, and its byte sizes/SHA-256 values match the uploaded files.
- Windows reports valid SignPath Authenticode signatures for the launcher, the installed SMU app and the update helper, with signer continuity.
- The installed runtime matches the update bundle, and upstream libraries and drivers retain their original bytes.
- A stock V3.3.x client offers **Open download page**, and installation preserves existing profiles.
- Run a native Windows install/upgrade/uninstall smoke test. Do not enable automatic replacement merely because manual installation works.
- The Rust macOS app contains both `arm64` and `x86_64` slices (including the updater helper and SDL3), is named `Spencer Macro Utilities.app`, and passes `codesign --verify --deep --strict` with an ad-hoc signature. Automatic installation must stay disabled without a stable signer.
- Verify the DMG checksum and mount it to inspect the app and `/Applications` shortcut. The headless Rust DMG has a plain Finder layout; if `SMU_MACOS_DMG_LAYOUT=finder` is selected, also verify the decorated icon placement. Confirm the app does not attempt automatic replacement from a read-only DMG/App Translocation.
- `nix flake check --no-update-lock-file` passes, and a trusted aarch64 builder validates the native aarch64 output when that build is part of the release process.
- The Linux ZIP contains exactly the documented package choices, `THIRD_PARTY_NOTICES.md`, and matching `SHA256SUMS`.
- Package-manager installation modes that cannot safely self-update direct the user to their package manager instead.
- A forced updater check/download/apply failure still exposes the hard-coded **Open latest release** fallback to `https://github.com/Spencer0187/Spencer-Macro-Utilities/releases/latest`.

Do not publish merely because packaging completed. Platform-specific signing, migration, update, rollback, and installer behavior must be validated on the actual target operating systems.
