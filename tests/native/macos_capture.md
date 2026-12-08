# Interactive macOS same-key capture acceptance test

Run on a logged-in macOS desktop, with an isolated SMU test profile. Do not
run while other macros or a second SMU instance are active. The receiver sends
E and F6 only while its own window is frontmost (a pending release is still
sent if focus changes). Do not switch windows during the test. If it aborts,
stop the test script in SMU before retrying.

1. Launch the SMU build under test and approve its Accessibility permission.
2. Import `scripts/examples/hold_key_to_repeat.smus`, enable it, set F6 as the
   activation key, disable target-application restriction, and keep both
   delays at 25 ms. Leave the script idle and disable all other macros.
3. Build a separate native test application from the repository root:

```sh
app="$HOME/Desktop/SMU Input Test Driver.app"
mkdir -p "$app/Contents/MacOS"
clang -fobjc-arc -framework Cocoa -framework ApplicationServices \
    tests/native/macos_capture_driver.m -o "$app/Contents/MacOS/SMUInputTestDriver"
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>SMUInputTestDriver</string>
<key>CFBundleIdentifier</key><string>com.spencer0187.smu.input-test-driver</string>
<key>CFBundleName</key><string>SMU Input Test Driver</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
</dict></plist>
PLIST
codesign --force --deep --sign - "$app"
open -n --stdout "$HOME/Desktop/smu-capture-driver.log" "$app"
```

Approve the driver in Accessibility if requested (add the Desktop app
manually if the native prompt does not populate the list). Relaunch if the
permission check expires. The driver opens its own event-receiver window.

Expected result: `ALL PASSED`. The receiver checks normal E delivery, F6
activation, balanced SMU-tagged E output, zero external E leakage during a
1.7-second trigger hold, release stopping repetition, F6 cancellation during
a hold, and normal E delivery after cancellation.

This exercises native CoreGraphics delivery and the full running SMU Lua
path, including input filtering and tagging. The external trigger is an
independent untagged CGEvent source, not a hardware keyboard. To verify a
physical keyboard as well, activate the same script manually, hold E in a
harmless text editor, release E, then use F6 to stop the script. Verify normal
key behavior is restored. Do not claim physical HID coverage from the
automated receiver alone.
