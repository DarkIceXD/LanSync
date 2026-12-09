# LANSync

LANSync keeps a folder in sync across Linux and Android devices on a local IPv4 network. Each device keeps a local copy. Paired devices automatically choose an online host and exchange changes over encrypted connections.

## Install

| Platform | Installation |
| --- | --- |
| Android 8+ (ARM64 or x86-64) | Open `LANSync.apk` on the device and follow the installation prompt. |
| Debian or Ubuntu (x86-64, GTK 4.14+) | Run `sudo apt install ./LANSync-Linux-amd64.deb`. Launch **LANSync** from the applications menu or use `lansync` in a terminal. |
| Other x86-64 Linux distributions (GTK 4.14+) | Extract `LANSync-Linux-x86_64.tar.gz` and launch `LANSync/lansync-gui`. |

On Android, the default **LANSync files** folder appears in the system file picker and needs no storage permission. Uninstalling the app deletes this folder. To sync an existing folder, select **Choose folder → Choose a shared folder** and pick a writable subfolder on primary shared storage. On Android 11+, this option requires **All files access**.

## Pair devices

Choose a local folder on each device. The folder names can differ. On Linux, the app and CLI share the same default profile.

| Step | In the app | In the terminal |
| --- | --- | --- |
| 1. Create the group | Select **Create invitation**. | Run `lansync invite "$HOME/Sync"`. |
| 2. Join the group | Select **Enter pairing code** and paste the invitation code. | Run `lansync join "$HOME/Sync"` and paste the code at the prompt. |
| 3. Start both devices | Select **Start sync** on each. | Run `lansync run` on each and leave it running. |

Share each code privately. The first guest to authenticate with it claims the invitation. To add another guest, pause the device that created the group (**Pause sync** or Ctrl-C), select **Add device** or run `lansync add-device`, then repeat steps 2 and 3 with the new guest.

Android keeps syncing in the background. Closing the Linux window stops sync.

## How peers communicate

The invitation creator is the preferred host. Each joining device completes one sync with the creator to receive a signed membership credential and shared file history. **If you're upgrading an existing group, update the devices and sync each one with the original host once.** Existing pairings carry over.

If B created the group and goes offline, A and C discover each other on the LAN. Both use the same ordering of device public keys to choose which one accepts connections. Two-way edits and deletions continue to sync. When B returns, it picks up their changes. Independent edits to the same file are reported as conflicts.

Discovery uses encrypted broadcasts on UDP 43173. Each device listens on TCP 43174 by default and advertises its listening port. Devices verify one another’s membership and identity before exchanging files. Keep **Start sync** active on the devices you want to participate.

If broadcasts are blocked, enter a reachable peer’s IPv4 address under **Connection** on a joining device. From the CLI, use `lansync run --connect 192.168.1.20:43174`. Use the invitation creator’s address for the first sync. Subsequent runs can connect to any enrolled device. By default, devices wait five seconds between outgoing rounds. Use `--interval 60` to wait a minute or `--once` for one round (exit codes 0 for success, 1 for an error, 2 for conflicts).

## What gets synced

- **Two-way sync** propagates new files, edits and deletions in either direction, including changes made offline. LANSync syncs regular files with UTF-8 paths, including hidden files. It skips empty directories, symbolic links and filesystem metadata.
- **Conflicts** arise when both sides change the same path differently, including when one side edits a file and the other deletes it. LANSync preserves both sides and continues syncing other files. To resolve a conflict, save any version you want to keep under a new name, then give the original file identical contents on both devices or delete it on both.
- **One-way delivery** removes a matching file from the sender after the recipient verifies its contents and acknowledges delivery. One-way deliveries keep their original recipients during failover. A joining device waits for the invitation creator’s receipt. The creator waits for every paired device, including offline devices. An interrupted delivery is retried. A destination with different contents produces a conflict.

To set up one-way delivery, pause the sender and add a pattern such as `Outbox/**` under **Manage push rules**, or run `lansync rules --add 'Outbox/**'`. Resume sync to deliver matching files, including ones already present. Configure the rule only on the sender. Removing it restores two-way sync, so previously delivered files can return.

On Linux, keys and sync history live in `$XDG_STATE_HOME/lansync` or `~/.local/state/lansync`. Keep the profile outside the sync folder. Leave the reserved `.lansync-work` directories in place for staging and recovery.

## Build and test

From the checkout root, build the CLI with Rust 1.88+ and run the engine and multi-device tests.

```sh
cargo build --locked
cargo test --locked
python3 tests/test_sync.py -v
```

The graphical apps use the same Rust engine and a shared NSH interface. For the Linux GUI, install Rust 1.97+, a C/C++ toolchain, pkg-config and the GTK 4.14+ development files. After building the CLI, run `cargo gui` to launch the app. Run `cargo test --locked --manifest-path app/Cargo.toml` for the GUI tests.

Release packages are written to `dist/`.

- For Linux, install Python 3 and `dpkg-deb`, add the `x86_64-unknown-linux-musl` Rust target, and run [packaging/linux.sh](packaging/linux.sh).
- For Android, install Python 3, zip/unzip and a JDK. Set `ANDROID_HOME` to the SDK with platform 35 and build-tools 35.0.0, `ANDROID_NDK_HOME` to the NDK (r27d), and `NSH_ANDROID_AAR` to the release `nsh.aar` from the [NSH 0.9.0 Android embedding SDK](https://github.com/longbridge/nsh/releases/download/v0.9.0/nsh-embed-android.zip). Add the `aarch64-linux-android` and `x86_64-linux-android` Rust targets, then run [packaging/android.sh](packaging/android.sh). Keep the signing directory for future APK updates.
