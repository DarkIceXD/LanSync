# LANSync

Keeps a folder in sync between Linux, Windows and Android devices on the same local IPv4 network, in both directions and encrypted.

## Install

- **Android 8+:** Open `LANSync.apk`.
- **Linux (x86-64, GTK 4.14+):** Make `LANSync-x86_64.AppImage` executable and open it.
- **Windows 10 1809+ (x86-64):** Open `LANSync-setup.exe`. If Windows warns that it does not know the app, select **More info**, then **Run anyway**. Allow access to private networks when the firewall asks.
- **Without a desktop:** Put the `lansync` command (`lansync.exe` on Windows) in your `PATH`.

> **Uninstalling the Android app deletes its default folder, LANSync files.** To sync a folder that stays, select **Choose a shared folder** (Android 11+, needs **All files access**).

## Pair

1. Choose a folder on each device.
2. On the first device, select **Create invitation**.
3. On the second, select **Enter pairing code**. Keep the code private; it works once, within 24 hours. **Cancel code** ends that early.

Both then sync by themselves whenever LANSync is open, until you select **Pause sync**.

All devices need the same version of LANSync.

All devices are equal: any of them can add others and sync with any other, so losing one doesn't stop the rest. To add a device, select **Add device** on any paired device.

To remove a device, select **Remove** next to it on any other one. The files already on it stay there. Each of the others stops syncing with it once it syncs with a device that knows about the removal. If the removed device added others that the one you removed it on had not heard of yet, those go as well; add them again if they are yours.

To sync another folder, select **Change folder**. The new one fills up from the other devices, which get the files that are already in it. The files in the former folder stay there, but no longer sync.

If the devices don't find each other, enter the first device's IP address under **Connection** on the second, and allow UDP 43173 and TCP 43174 in the firewall.

Android syncs in the background. While the phone is neither in use nor charging, it only looks for changes about every 15 minutes, to save its battery. On Linux and Windows, closing the window stops sync.

## What happens to your files

- **Edited on two devices:** Both versions are kept, one as `name (conflict from Pixel 8, 1a2b).ext`. The app asks which one you want and deletes the other on all devices, unless you keep both.
- **Edited on one, deleted on another:** The edited file is restored.
- **Still being written, or locked by another program on Windows:** The file syncs once that stops. Others don't wait for it.
- **Names that a device can't store:** Files such as `a:b` or `nul.txt`, and those that differ from another one only in upper and lower case, don't sync with Windows devices and shared Android folders until you rename them. Other devices sync them directly with each other, not through such a device.
- **Can't be read or stored for another reason**, such as missing access or a full disk: LANSync names the file and the reason, and syncs the others.
- **Interrupted:** Large files continue where they stopped.
- **Not synced:** Empty folders, symbolic links, permissions and other metadata. A file that another device edits keeps the permissions it has on this one.

A sync folder can have 200,000 files. LANSync remembers the last 100,000 deletions, so a device that missed more than that can bring deleted files back.

Leave the `.lansync-work` folder alone; it is needed for recovery. If other drives are mounted inside the sync folder, each has one too. Keys and history are in `~/.local/state/lansync` on Linux and in `%LOCALAPPDATA%\lansync` on Windows.

## Command line

```sh
lansync invite ~/Sync   # first device, prints the code
lansync join ~/Sync     # other device, asks for the code
lansync run             # both

lansync add-device      # any paired device, prints a code for one more
lansync cancel-code     # makes the unused code useless
lansync devices         # lists IDs and names
lansync remove-device 1a2b3c4d
lansync change-folder ~/Documents/Sync
```

`lansync run --once` syncs once and returns exit status 2 if files need your attention.

The command and the app share one profile, so only one can run at a time. See `lansync --help` for more.

## Build

Open the repository in its [dev container](https://code.visualstudio.com/docs/devcontainers/containers), then:

```sh
./packaging/build.sh    # everything into dist/, or add linux or android
cargo build && cargo test --workspace
LANSYNC_BIN="$CARGO_TARGET_DIR/debug/lansync" python3 tests/test_sync.py
```

Building the container accepts the [Android SDK license](https://developer.android.com/studio/terms).

Keep the `lansync-android-signing` volume. It holds the signing key, and Android only accepts updates signed with the same one.

The Windows package needs Windows with Rust, [nsh](https://github.com/longbridge/nsh) 0.11.1, the Visual Studio Build Tools, Python and Inno Setup 6. Run `./packaging/build.sh windows` in Git Bash.

GitHub Actions tests and builds all three; the packages are at the bottom of each run's page. To sign its APK with your key, add two repository secrets with what these print in the dev container:

```sh
base64 -w0 ~/.local/share/lansync-build/signing/lansync.p12   # ANDROID_KEYSTORE
cat ~/.local/share/lansync-build/signing/password             # ANDROID_KEYSTORE_PASSWORD
```
