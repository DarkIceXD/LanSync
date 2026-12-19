//! One authenticated, ordered sync round. Only the executor applies peer file changes.
mod conflict;
mod enroll;
mod execute;
mod manifest;
mod plan;

use crate::{
    files::Tree,
    model::{Clock, ConnectionSide, Entry, VersionSource, MAX_PATHS},
    profile::Config,
    report::Reporter,
    store::Store,
    wire::{Authenticated, Channel},
};
use anyhow::{ensure, Context, Result};
use data_encoding::HEXLOWER;
use lansync_contract::{Event, ProfileRole};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    Invitation(usize),
    Group,
}

impl Link {
    fn establish(
        auth: Authenticated,
        config: &mut Config,
        store: &Store,
        reporter: Reporter,
    ) -> Result<Self> {
        match auth {
            Authenticated::Invitation {
                slot,
                remote,
                new_pin,
            } => {
                if new_pin {
                    store.pin_peer(config, slot, remote)?;
                    reporter.emit(Event::PeerPinned {
                        device: HEXLOWER.encode(&remote[..8]),
                    });
                }
                Ok(Self::Invitation(slot))
            }
            Authenticated::Group(key) => {
                ensure!(
                    config.role != ProfileRole::Creator
                        || config.pairings().any(|pair| pair.peer == Some(key)),
                    "member has no invitation record"
                );
                Ok(Self::Group)
            }
        }
    }
}

// Both peers finish preflight before sending bytes, issuing receipts or updating
// history from the other peer. Enrollment can also include existing group history.
fn check_capacity(local: usize, remote: usize, limit: usize) -> Result<()> {
    let count = local.max(remote);
    ensure!(
        count <= limit,
        "sync would require {count} history paths (limit {limit})"
    );
    Ok(())
}

pub fn sync(
    ch: &mut Channel,
    config: &mut Config,
    store: &Store,
    tree: &Tree,
    side: ConnectionSide,
    auth: Authenticated,
    reporter: Reporter,
) -> Result<usize> {
    let link = Link::establish(auth, config, store, reporter)?;
    let id = HEXLOWER.encode(&config.identity());
    let (history, generation, source) = match link {
        Link::Invitation(slot) => (
            store.peer_history(slot),
            &mut config.pairing_mut(slot).folder_generation,
            VersionSource::Pair(side),
        ),
        _ => (
            store.group_history(),
            &mut config.group_generation,
            VersionSource::Group(&id),
        ),
    };
    let recovering = *generation != tree.generation;
    let started = Instant::now();
    let (found, bytes) = tree.scan()?;
    let scanned = Instant::now();
    let previous = history.recover_and_checkpoint()?;
    for (path, entry) in &previous {
        if !found.contains_key(path) && entry.hash.is_some() {
            ensure!(
                tree.absent(path)
                    .with_context(|| format!("checking missing file {path:?}"))?,
                "folder changed during scan"
            );
        }
    }
    let snapshot = plan::snapshot(previous, found, recovering, source)?;
    if snapshot.changed {
        history.checkpoint(&snapshot.index)?;
    }
    if recovering {
        *generation = tree.generation;
        store.save_config(config)?;
    }
    let group = !matches!(link, Link::Invitation(_));
    let prepared = Instant::now();
    let (remote, sent) = match side {
        ConnectionSide::Initiator => {
            let sent = manifest::send(ch, &snapshot.index)?;
            (manifest::receive(ch, group)?, sent)
        }
        ConnectionSide::Responder => {
            let remote = manifest::receive(ch, group)?;
            (remote, manifest::send(ch, &snapshot.index)?)
        }
    };
    let exchanged = Instant::now();
    let enrollment = match link {
        Link::Invitation(slot) if config.role == ProfileRole::Creator => Some(enroll::Creator {
            slot,
            group: store.group_history().recover_and_checkpoint()?,
        }),
        _ => None,
    };
    let missing = Entry {
        clock: Clock::empty(source),
        hash: None,
    };
    let copies = conflict::reserve(&snapshot.index, &remote, &missing, |path| {
        let free = snapshot.index.contains_key(path)
            || (enrollment
                .as_ref()
                .is_none_or(|creator| !creator.group.contains_key(path))
                && tree.vacant(path)?);
        ch.write_json(&free)?;
        let peer_free = ch.read_json::<bool>()?;
        Ok(free && peer_free)
    })?;
    let size = copies.additional
        + plan::projected_size(
            &snapshot.index,
            &remote,
            enrollment.as_ref().map(|creator| &creator.group),
        );
    ch.write_json(&size)?;
    check_capacity(size, ch.read_json()?, MAX_PATHS)?;

    let executor = execute::Executor {
        ch,
        tree,
        history,
        reporter,
    };
    let ready = Instant::now();
    let (conflicts, index) = executor.execute(snapshot, &remote, &missing, copies)?;
    ch.write_json(&"complete")?;
    ensure!(
        ch.read_json::<String>()? == "complete",
        "incomplete sync round"
    );
    if !group {
        enroll::enroll(ch, config, store, tree, index, enrollment)?;
    }
    if reporter.stats {
        let stats = serde_json::json!({
            "scan_us":(scanned-started).as_micros(),
            "prepare_us":(prepared-scanned).as_micros(),
            "exchange_us":(exchanged-prepared).as_micros(),
            "preflight_us":(ready-exchanged).as_micros(),
            "execute_us":ready.elapsed().as_micros(),
            "scanned_bytes":bytes,
            "manifest_bytes":sent.bytes,
            "manifest_records":sent.records,
        });
        eprintln!("stats {stats}");
    }
    Ok(conflicts)
}
