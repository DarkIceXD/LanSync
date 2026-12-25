//! One authenticated, ordered sync round. Only the executor applies peer file changes.
mod conflict;
mod execute;
mod manifest;
mod plan;

use crate::{
    control::{Control, Event},
    files::{Scan, Tree},
    group::{Group, Introduction, short_id},
    model::{Clock, MAX_PATHS},
    profile::{Config, Device},
    progress::Meter,
    store::Store,
    wire::{Channel, Peer, Side},
};
use anyhow::{Context, Result, ensure};
use data_encoding::HEXLOWER;
use std::{net::TcpStream, time::Instant};

// Without a group, this tells the other device that it was removed.
fn send_group(ch: &mut Channel, group: Option<&Group>) -> Result<()> {
    ch.write_json(&group.map(|group| (&group.secret, &group.members)))?;
    group.map_or(Ok(()), |group| ch.write_json(&group.removed))
}

fn receive_group(ch: &mut Channel) -> Result<Option<Group>> {
    let Some((secret, members)) = ch.read_json()? else {
        return Ok(None);
    };
    Ok(Some(Group {
        secret,
        members,
        removed: ch.read_json()?,
    }))
}

// An invited device gets the group on first contact, or again if it could not
// save it. Both sides then continue with the same round as any two members.
fn pair(
    ch: &mut Channel,
    slot: usize,
    device: [u8; 32],
    config: &mut Config,
    store: &Store,
    control: &Control,
) -> Result<()> {
    let (identity, signing) = (config.identity(), config.signing_key());
    if let Some(group) = &mut config.group {
        let introduction: Introduction = ch.read_json()?;
        let used = config.invitations[slot].device.replace(device);
        if used.is_none() {
            let known = group.find(&device).is_some() || group.removed(&device);
            ensure!(!known, "device was already paired");
            group.add(device, introduction, identity, &signing);
            // Use up the invitation before the device can act on it.
            store.save_config(config)?;
        }
        send_group(ch, config.group.as_ref())?;
        if used.is_some() {
            return Ok(());
        }
    } else {
        ch.write_json(&Introduction {
            name: config.name.clone(),
            key: signing.verifying_key(),
        })?;
        let group = receive_group(ch)?.context("incomplete invitation")?;
        ensure!(group.find(&identity).is_some(), "incomplete invitation");
        config.group = Some(group);
        config.invitations.clear();
        store.save_config(config)?;
    }
    let name = config.group()?.name(&device);
    control.emit(Event::Paired { name });
    Ok(())
}

// Every round starts with the device lists, so news of who joined or was
// removed spreads like changes to files do.
fn greet(
    ch: &mut Channel,
    side: Side,
    device: [u8; 32],
    config: &mut Config,
    store: &Store,
    control: &Control,
) -> Result<()> {
    let identity = config.identity();
    let group = config.group.as_mut().context("pair this device first")?;
    let removed = group.removed(&device);
    let ours = (!removed).then_some(&*group);
    // Taking turns works for lists of any size, unlike both sending at once.
    let theirs = match side {
        Side::Initiator => {
            send_group(ch, ours)?;
            receive_group(ch)?
        }
        Side::Responder => {
            let theirs = receive_group(ch)?;
            send_group(ch, ours)?;
            theirs
        }
    };
    ensure!(
        !removed,
        "{} was removed from this group",
        group.name(&device)
    );
    let Some(theirs) = theirs else {
        ensure!(
            group.find(&device).is_some(),
            "an unknown device refused to sync"
        );
        group.remove(&identity);
        store.save_config(config)?;
        return config.ensure_member();
    };
    let before = group.clone();
    let changes = group.merge(&device, theirs)?;
    // Its list shows that the device saved the group, so it will not pair again.
    let invitations = config.invitations.len();
    config.invitations.retain(|invitation| {
        let done = |used| used == device || group.removed(&used);
        !invitation.device.is_some_and(done)
    });
    if *group != before || config.invitations.len() != invitations {
        store.save_config(config)?;
    }
    changes.into_iter().for_each(|change| control.emit(change));
    Ok(())
}

// Both peers finish preflight before sending bytes, issuing receipts or updating
// history from the other peer.
fn check_capacity(local: usize, remote: usize, limit: usize) -> Result<()> {
    let count = local.max(remote);
    ensure!(
        count <= limit,
        "sync would require {count} history paths (limit {limit})"
    );
    Ok(())
}

/// Runs a round. Returns the other device and the unresolved conflicts.
pub fn sync(
    socket: TcpStream,
    side: Side,
    store: &Store,
    tree: &Tree,
    control: &Control,
) -> Result<([u8; 32], usize)> {
    let mut config = store.config()?;
    let (mut ch, peer) = Channel::open(socket, side, &config, control).context("connecting")?;
    let device = match peer {
        Peer::Unverified(device) => device,
        Peer::Invited { slot, device } => {
            pair(&mut ch, slot, device, &mut config, store, control)?;
            device
        }
    };
    greet(&mut ch, side, device, &mut config, store, control)?;

    control.emit(Event::RoundStarted(Device {
        id: short_id(&device),
        name: config.group()?.name(&device),
    }));
    let identity = config.identity();
    let id = HEXLOWER.encode(&config.author.unwrap_or(identity));
    let recovering = config.generation != tree.generation;
    let started = Instant::now();
    let Scan {
        files: mut found,
        changing,
        hashed_bytes: scanned_bytes,
    } = tree.scan()?;
    if let Some(path) = changing.first() {
        control.emit(Event::Skipped {
            path: path.clone(),
            count: changing.len(),
        });
    }
    let scanned = Instant::now();
    let previous = store.recover_and_checkpoint()?;
    for (path, entry) in &previous {
        if let Some(hash) = &entry.hash
            && !found.contains_key(path)
            && !tree
                .absent(path)
                .with_context(|| format!("checking missing file {path:?}"))?
        {
            ensure!(changing.contains(path), "folder changed during scan");
            // Neither deleted nor ready. Its last version stands until it is.
            found.insert(path.clone(), hash.clone());
        }
    }
    let (index, changed) = plan::observe(previous, found, recovering, &id)?;
    if changed {
        store.checkpoint(&index)?;
    }
    if recovering {
        config.generation = tree.generation;
        store.save_config(&config)?;
    }
    let prepared = Instant::now();
    let (remote, sent) = match side {
        Side::Initiator => {
            let sent = manifest::send(&mut ch, &index)?;
            (manifest::receive(&mut ch)?, sent)
        }
        Side::Responder => {
            let remote = manifest::receive(&mut ch)?;
            (remote, manifest::send(&mut ch, &index)?)
        }
    };
    let exchanged = Instant::now();
    let group = config.group()?;
    // A device that relays an edit is not the one that made it. Greeting left
    // both devices with the same members, so they agree on this.
    let origin = |clock: &Clock, other: &Clock, ours: bool| {
        let mut authors = clock.ahead(other);
        let author = authors.next().filter(|_| authors.next().is_none());
        author.and_then(|id| group.author(id)).map_or_else(
            || group.name(if ours { &identity } else { &device }),
            str::to_owned,
        )
    };
    let copies = conflict::reserve(&index, &remote, origin, |path| {
        let free = index.contains_key(path) || tree.vacant(path)?;
        ch.write_json(&free)?;
        let peer_free = ch.read_json::<bool>()?;
        Ok(free && peer_free)
    })?;
    let size = copies.additional + plan::projected_size(&index, &remote);
    let outgoing: u64 = execute::outgoing(&index, &remote, &copies)
        .map(|path| tree.size(path))
        .sum();
    ch.write_json(&(size, outgoing))?;
    let (remote_size, incoming): (usize, u64) = ch.read_json()?;
    check_capacity(size, remote_size, MAX_PATHS)?;

    let ready = Instant::now();
    let conflicts = execute::Executor {
        ch: &mut ch,
        tree,
        store,
        control,
        meter: Meter::new(control, outgoing.saturating_add(incoming)),
    }
    .execute(index, &remote, &copies)?;
    ch.write_json(&"complete")?;
    ensure!(
        ch.read_json::<String>()? == "complete",
        "incomplete sync round"
    );
    control.emit(Event::Stats(serde_json::json!({
        "scan_us": (scanned - started).as_micros(),
        "prepare_us": (prepared - scanned).as_micros(),
        "exchange_us": (exchanged - prepared).as_micros(),
        "preflight_us": (ready - exchanged).as_micros(),
        "execute_us": ready.elapsed().as_micros(),
        "scanned_bytes": scanned_bytes,
        "manifest_bytes": sent.bytes,
        "manifest_records": sent.records,
    })));
    Ok((device, conflicts))
}
