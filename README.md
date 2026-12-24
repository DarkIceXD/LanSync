# LANSync

Keeps a folder in sync between Linux and Android devices on the same local IPv4 network, in both directions and encrypted.

## Install

- **Android 8+:** Open `LANSync.apk`.
- **Linux (x86-64, GTK 4.14+):** Extract `LANSync-Linux-x86_64.tar.gz` and run `LANSync/LANSync`.
- **Linux without a desktop:** Put the `lansync` command in your `PATH`.

> **Uninstalling the Android app deletes its default folder, LANSync files.** To sync a folder that stays, select **Choose a shared folder** (Android 11+, needs **All files access**).

## Pair

1. Choose a folder on each device.
2. On the first device, select **Create invitation**.
3. On the second, select **Enter pairing code**. Keep the code private; it works once.
4. Select **Start sync** on both.

All devices are equal: any of them can add others and sync with any other, so losing one doesn't stop the rest. To add a device, pause sync on any paired device and select **Add device**.

To remove a device, pause sync on any other one and select **Remove** next to it. The files already on it stay there. Each of the others stops syncing with it once it syncs with a device that knows about the removal.

If the devices don't find each other, enter the first device's IP address under **Connection** on the second, and allow UDP 43173 and TCP 43174 in the firewall.

Android syncs in the background. On Linux, closing the window stops sync.

## What happens to your files

- **Edited on two devices:** Both versions are kept, one as `name (conflict-…).ext`.
- **Edited on one, deleted on another:** The edited file is restored.
- **Still being written:** The file syncs once it stops changing. Others don't wait for it.
- **Not synced:** Empty folders, symbolic links, permissions and other metadata.

Leave `.lansync-work` folders alone; they are needed for recovery. On Linux, keys and history are in `~/.local/state/lansync`.

## Command line

```sh
lansync invite ~/Sync   # first device, prints the code
lansync join ~/Sync     # other device, asks for the code
lansync run             # both

lansync add-device      # any paired device, prints a code for one more
lansync devices         # lists IDs and names
lansync remove-device 1a2b3c4d
```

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
