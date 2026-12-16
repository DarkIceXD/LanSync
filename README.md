# LANSync

LANSync keeps a folder in sync across Linux and Android devices on the same local IPv4 network. Each device has its own copy. Edits and deletions travel both ways over encrypted connections.


## Install

| Platform | Installation |
| --- | --- |
| Android 8+ (ARM64 or x86-64) | Open `LANSync.apk`. |
| Debian or Ubuntu (x86-64) | Run `sudo apt install ./LANSync-Linux-amd64.deb`. |
| Other x86-64 Linux distributions | Extract `LANSync-Linux-x86_64.tar.gz` and run `LANSync/lansync-gui`. |

The Linux app requires GTK 4.14+. On Android, **LANSync files** needs no storage permission. **Uninstalling the app deletes this folder.** To use an existing folder, select **Choose folder → Choose a shared folder**. Android 11+ requires **All files access** for shared folders.

## Pair your devices

1. Choose a folder on each device. The folder names can differ.
2. On the first device, select **Create invitation**. Share the single-use code privately.
3. On the second device, select **Enter pairing code** and paste the code.
4. Select **Start sync** on both devices and let the first sync finish.

To add another device, pause sync on the invitation creator, select **Add device**, then repeat steps 3 and 4.

Android syncs in the background. Closing the Linux window stops sync.

## How syncing works

Each new device syncs with the invitation creator once. After that, any two enrolled devices can sync directly. They compare file contents and version histories before transferring changes.

For example, a tablet can pass a phone edit to a laptop even if the phone and laptop are never online together.

```mermaid
sequenceDiagram
    participant L as Laptop (creator)
    participant P as Phone
    participant T as Tablet
    Note over L,T: All three have the same notes.txt
    Note over L: Laptop goes offline
    P->>P: Edit notes.txt
    P->>T: Sync the edit
    Note over P: Phone goes offline
    Note over L: Laptop comes back online
    T->>L: Sync the phone's edit
    Note over L,T: All three now have the edited file
```

LANSync syncs regular files with UTF-8 paths, including hidden files. It skips empty directories, symbolic links and filesystem metadata.

## What if two devices edit the same file offline?

**Neither device wins automatically.** LANSync compares the two versions’ histories. File timestamps don’t break ties.

```mermaid
flowchart TD
    A{"Same contents or both deleted?"}
    A -->|Yes| B["Combine histories without copying data"]
    A -->|No| C{"Does one version build on the other?"}
    C -->|Yes| D["Apply the newer edit or deletion"]
    C -->|No| E["Flag a conflict and keep each side as it is"]
```

Independent edits that produce different files conflict, even on different lines. An edit and a deletion also conflict. Each device keeps its local state while other files continue syncing.

**To resolve it**, save any extra versions under new names. Make the original file identical on all affected devices, or delete it everywhere. Sync again.

## Reference

<details>
<summary>Linux CLI and connection troubleshooting</summary>

The app and CLI share a profile.

| Device | Command |
| --- | --- |
| First | `lansync invite "$HOME/Sync"` |
| Joining | `lansync join "$HOME/Sync"` and paste the code |
| Both | `lansync run` |
| Creator, after stopping with Ctrl-C | `lansync add-device` |

Discovery uses UDP 43173. Sync uses TCP 43174 by default. If discovery fails, enter the creator's address under **Connection** on the joining device, or run `lansync run --connect 192.168.1.20:43174`. After the first sync, any reachable group member works.

- `--interval 60` runs a round every minute.
- `--once` runs one round. Exit codes are 0 for success, 1 for errors and 2 for conflicts.
- `--events=jsonl` writes events to stdout. `--stats` writes timing and transfer statistics to stderr.

</details>

<details>
<summary>Storage and recovery</summary>

Keep the Linux profile outside the synced folder. Keys and history live in `$XDG_STATE_HOME/lansync` or `~/.local/state/lansync`. Leave `.lansync-work` directories in place for recovery.

Each history index supports 100,000 paths, including deletion records. Peers check this limit before transferring files.

</details>

<details>
<summary>Build and test</summary>

Start Docker. In VS Code, use [Dev Containers](https://marketplace.visualstudio.com/items?itemName=ms-vscode-remote.remote-containers) → **Reopen in Container**. The first build accepts the [Android SDK license](https://developer.android.com/studio/terms). Rebuild older containers for NSH 0.10.0.

Run `./packaging/linux.sh` or `./packaging/android.sh` in the container. Packages appear in `dist/`.

Android updates require the original signing key. The container keeps it in the `lansync-android-signing` volume. For an existing external key, copy the signing directory's contents into `~/.local/share/lansync-build/signing/` before building.

```sh
cargo build --locked
cargo test --locked
LANSYNC_BIN="${CARGO_TARGET_DIR:-target}/debug/lansync" python3 tests/test_sync.py -v
cargo test --locked --manifest-path app/Cargo.toml
```

For large history tests and benchmarks, use a release build.

```sh
cargo build --release --locked
export LANSYNC_BIN="${CARGO_TARGET_DIR:-target}/release/lansync"
LANSYNC_LARGE_TESTS=1 python3 tests/test_sync.py -v
python3 -B tests/benchmark_sync.py --stats
```

</details>
