# LANSync

LANSync keeps a folder in sync across Linux and Android devices on a local IPv4 network. Each device keeps a local copy and exchanges changes over encrypted connections.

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

Sync each new device with the invitation creator once to enroll it. Enrolled devices can sync with each other while the creator is offline. When upgrading an existing group, update all devices and sync each one with the creator once.

Peers discover each other on UDP 43173 and listen on TCP 43174 by default. If broadcasts are blocked, enter the creator’s IPv4 address under **Connection** for the first sync. After enrollment, any reachable peer works. From the CLI, run `lansync run --connect 192.168.1.20:43174`. Use `--interval 60` for one round per minute or `--once` for one round (exit codes 0 for success, 1 for an error, 2 for conflicts).

## What gets synced

- **Two-way sync** propagates new files, edits and deletions in either direction, including changes made offline. LANSync syncs regular files with UTF-8 paths, including hidden files. It skips empty directories, symbolic links and filesystem metadata.
- **Conflicts** arise when both sides change the same path differently, including when one side edits a file and the other deletes it. LANSync preserves both sides and continues syncing other files. To resolve a conflict, save any version you want to keep under a new name, then give the original file identical contents on both devices or delete it on both.
- **One-way delivery** removes a matching file from the sender after the recipient verifies its contents and acknowledges delivery. One-way deliveries keep their original recipients during failover. A joining device waits for the invitation creator’s receipt. The creator waits for every paired device, including offline devices. An interrupted delivery is retried. A destination with different contents produces a conflict.

To set up one-way delivery, pause the sender and add a pattern such as `Outbox/**` under **Manage push rules**, or run `lansync rules --add 'Outbox/**'`. Resume sync to deliver matching files, including ones already present. Configure the rule only on the sender. Removing it restores two-way sync, so previously delivered files can return.

On Linux, keys and sync history live in `$XDG_STATE_HOME/lansync` or `~/.local/state/lansync`. Keep the profile outside the sync folder. Leave the reserved `.lansync-work` directories in place for staging and recovery.

## Build from source

1. Start Docker and open this checkout in VS Code with the [Dev Containers extension](https://marketplace.visualstudio.com/items?itemName=ms-vscode-remote.remote-containers).
2. Run **Dev Containers: Reopen in Container** from the Command Palette. The first build downloads the Rust, GTK and Android tools and accepts the [Android SDK license](https://developer.android.com/studio/terms).
3. In the VS Code terminal, run the script for the package you want.

| Build | Command | Output in `dist/` |
| --- | --- | --- |
| Linux desktop and CLI | `./packaging/linux.sh` | `LANSync-Linux-amd64.deb` and `LANSync-Linux-x86_64.tar.gz` |
| Android | `./packaging/android.sh` | `LANSync.apk` |

The container stores the Android signing key in the `lansync-android-signing` Docker volume across rebuilds. To update an APK you signed outside the container, copy its original signing directory’s contents into `~/.local/share/lansync-build/signing/` in the container before building.

Run the CLI, multi-device and GUI tests from the same terminal.

```sh
cargo build --locked
cargo test --locked
LANSYNC_BIN="$CARGO_TARGET_DIR/debug/lansync" python3 tests/test_sync.py -v
cargo test --locked --manifest-path app/Cargo.toml
```
