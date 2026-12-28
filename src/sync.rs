//! One authenticated, ordered sync round. Only the executor applies peer file changes.
mod conflict;
mod execute;
mod manifest;
mod plan;

use crate::{
    control::{Control, Event, Reason, report},
    files::{Room, Scan, Tree},
    group::{Group, Introduction, short_id},
    model::{Author, Clock, MAX_FILES, Manifest},
    names,
    profile::{Config, Device},
    progress::Meter,
    store::Store,
    wire::{Channel, Peer, Side},
};
use anyhow::{Context, Result, ensure};
use conflict::Copies;
use manifest::Remote;
use plan::{Action, Plan, Way, decide};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

// Without a group, this tells the other device that it was removed.
fn send_group(ch: &mut Channel, group: Option<&Group>) -> Result<()> {
    ch.write_json(&group.map(|group| (&group.secret, &group.members)))?;
    group.map_or(Ok(()), |group| {
        ch.write_json(&(&group.removed, &group.former))
    })
}

fn receive_group(ch: &mut Channel) -> Result<Option<Group>> {
    let Some((secret, members)) = ch.read_json()? else {
        return Ok(None);
    };
    let (removed, former) = ch.read_json()?;
    Ok(Some(Group {
        secret,
        members,
        removed,
        former,
    }))
}

// An invited device gets the group on first contact, or again if it could not
// save it. Both sides then continue with the same round as any two members.
fn pair(
    ch: &mut Channel,
    secret: [u8; 16],
    device: [u8; 32],
    config: &mut Config,
    store: &Store,
    control: &Control,
) -> Result<()> {
    let (identity, signing) = (config.identity(), config.signing_key());
    if let Some(group) = &mut config.group {
        let introduction: Introduction = ch.read_json()?;
        let mut invitations = config.invitations.iter_mut();
        let invitation = invitations.find(|i| i.secret == secret);
        let used = invitation
            .context("the pairing code is no longer valid")?
            .device
            .replace(device);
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
    // The other device can know that this one's inviter was removed.
    config.ensure_member()
}

fn swap<T: serde::Serialize, U: serde::de::DeserializeOwned>(
    ch: &mut Channel,
    side: Side,
    ours: &T,
) -> Result<U> {
    // Taking turns works for values of any size, unlike both sending at once.
    match side {
        Side::Initiator => {
            ch.write_json(ours)?;
            ch.read_json()
        }
        Side::Responder => {
            let theirs = ch.read_json()?;
            ch.write_json(ours)?;
            Ok(theirs)
        }
    }
}

// A process that ended between changing files and recording that left a plan.
// Whatever is as planned came from the other device, and is no edit from here.
fn complete(tree: &Tree, scan: &Scan, index: &mut Manifest, planned: Manifest) {
    let mut search = tree.search();
    for (path, entry) in planned {
        let done = match entry.file {
            Some(_) => scan.files.get(&path).copied() == entry.file,
            None => scan.reason(&path).is_none() && search.deleted(&path).unwrap_or(false),
        };
        if done {
            index.insert(path, entry);
        }
    }
}

// Files that are missing for another reason than a deletion keep their version.
fn keep_unavailable(
    tree: &Tree,
    scan: &mut Scan,
    index: &Manifest,
    control: &Control,
) -> Result<()> {
    let mut search = tree.search();
    for (path, entry) in index {
        let Some(file) = entry.file.filter(|_| !scan.files.contains_key(path)) else {
            continue;
        };
        if scan.reason(path).is_none() {
            match search.deleted(path) {
                Ok(true) => continue,
                Ok(false) => (), // It changed during the scan.
                Err(e) => scan.skip(path, Reason::of(&e)),
            }
            control.check()?;
        }
        scan.files.insert(path.clone(), file);
    }
    Ok(())
}

// The changes of this round that this device cannot take part in.
fn refuse(tree: &Tree, scan: &Scan, index: &Manifest, remote: &Remote) -> BTreeMap<String, Reason> {
    let mut refused = BTreeMap::new();
    let mut room = Room::default();
    let mut batch = tree.batch();
    let mut leaving = BTreeSet::new();
    let mut arriving = Vec::new();
    for (path, here, there) in remote.pairs(index) {
        let receives = match decide(here, there) {
            Action::Nothing | Action::Merge(_) => continue,
            Action::Send => false,
            Action::Receive => true,
            Action::Resolve => there.file.is_some(),
        };
        let reason = scan.reason(path).cloned();
        let obstacle = || {
            let arrived = there.file.map_or(0, |file| batch.arrived(path, file));
            tree.obstacle(path, there.file, arrived, &mut room)
        };
        if let Some(reason) = reason.or_else(|| receives.then(obstacle).flatten()) {
            refused.insert(path.to_owned(), reason);
        } else if receives && there.file.is_none() {
            leaving.insert(path);
        } else if receives && here.file.is_none() {
            arriving.push(path);
        }
    }
    let present = index.iter().filter(|(_, entry)| entry.file.is_some());
    let present = present.map(|(path, _)| path.as_str());
    let present = present.filter(|path| !leaving.contains(path));
    for path in names::refused(tree.limits, present, arriving.into_iter()) {
        refused.insert(path.to_owned(), Reason::Name);
    }
    refused
}

// Both peers finish preflight before sending bytes, issuing receipts or updating
// history from the other peer.
fn check_capacity(local: usize, remote: usize) -> Result<()> {
    let count = local.max(remote);
    ensure!(
        count <= MAX_FILES,
        "together, the devices have {count} files, but a sync folder can have {MAX_FILES}"
    );
    Ok(())
}

/// What a round came to.
pub struct Outcome {
    pub device: [u8; 32],
    /// How many files need the user.
    pub unresolved: usize,
    /// How long it took both devices to find that there is nothing to do.
    pub idle: Option<Duration>,
}

/// Runs a round with another device.
pub fn sync(
    mut ch: Channel,
    peer: Peer,
    side: Side,
    store: &Store,
    tree: &Tree,
    control: &Control,
) -> Result<Outcome> {
    let mut config = store.config()?;
    let device = match peer {
        Peer::Unverified(device) => device,
        Peer::Invited { secret, device } => {
            config.check_invitation(&secret, &device)?;
            pair(&mut ch, secret, device, &mut config, store, control)?;
            device
        }
    };
    greet(&mut ch, side, device, &mut config, store, control)?;
    // Only a member may keep this device busy for longer.
    ch.trust()?;

    let name = config.group()?.name(&device);
    control.emit(Event::RoundStarted(Device {
        id: short_id(&device),
        name: name.clone(),
    }));
    let identity = config.identity();
    let recovering = config.generation != tree.generation;
    if recovering {
        // An older folder can have come back, whose files are no new edits. As
        // in `change_folder`, a new author makes them unrelated to later ones.
        config.author = Some(rand::random());
    }
    let author = Author::of(&config.author.unwrap_or(identity));
    let started = Instant::now();
    let mut scan = tree.scan()?;
    let scanned = Instant::now();
    let (mut previous, planned) = store.take_index()?;
    let interrupted = planned.is_some();
    complete(tree, &scan, &mut previous, planned.unwrap_or_default());
    // What an older folder has there is unknown, so that keeps no version.
    if !recovering {
        keep_unavailable(tree, &mut scan, &previous, control)?;
    }
    let found = std::mem::take(&mut scan.files);
    let (mut index, changed) = plan::observe(previous, found, recovering, author)?;
    match interrupted {
        true => store.checkpoint(&index)?,
        false => store.record(&index, &changed)?,
    }
    if recovering {
        config.generation = tree.generation;
        store.save_config(&config)?;
    }
    let prepared = Instant::now();
    let (remote, sent) = manifest::exchange(&mut ch, side, &index)?;
    // Neither device touches a file that the other one cannot sync now.
    let mut refused = refuse(tree, &scan, &index, &remote);
    let theirs: BTreeMap<String, Reason> = swap(&mut ch, side, &refused)?;
    for (path, reason) in theirs {
        refused
            .entry(path)
            .or_insert_with(|| execute::of_peer(&name, reason));
    }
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
    let copies: Copies = conflict::reserve(&index, &remote, &refused, origin, |path| {
        let free = index.contains_key(path) || tree.vacant(path).unwrap_or(false);
        ch.write_json(&free)?;
        let peer_free = ch.read_json::<bool>()?;
        Ok(free && peer_free)
    })?;
    for path in &copies.nameless {
        let reason = Reason::blocked("no safe name is left for the second version");
        refused.insert(path.clone(), reason);
    }
    // Everything that keeps a file from syncing, whether another device needs it or not.
    let mut skipped = scan.skipped;
    skipped.extend(refused.clone());
    report(control, &skipped);

    let plan = Plan::new(&index, &remote, &refused, &copies);
    let size = plan::projected_size(&index, &remote, copies.additional);
    let mut batch = tree.batch();
    let arrived: BTreeMap<String, u64> = plan
        .transfers(Way::In)
        .filter_map(|item| {
            let arrived = batch.arrived(item.path, item.entry.file?);
            (arrived > 0).then(|| (item.path.to_owned(), arrived))
        })
        .collect();
    drop(batch);
    let (remote_size, arrived_there): (usize, BTreeMap<String, u64>) =
        swap(&mut ch, side, &(size, &arrived))?;
    check_capacity(size, remote_size)?;
    let total = |way, arrived: &BTreeMap<String, u64>| -> u64 {
        let sizes = plan.transfers(way).map(|item| {
            let arrived = arrived.get(item.path).copied().unwrap_or(0);
            item.entry.size().saturating_sub(arrived)
        });
        sizes.fold(0, u64::saturating_add)
    };
    let total = total(Way::Out, &arrived_there).saturating_add(total(Way::In, &arrived));

    let ready = Instant::now();
    let (updates, failed) = execute::Executor {
        ch: &mut ch,
        side,
        tree,
        store,
        control,
        meter: Meter::new(control, total),
        peer: &name,
        arrived: [arrived_there, arrived],
        skipped: BTreeMap::new(),
    }
    .execute(plan)?;
    report(control, &failed);
    skipped.extend(failed);
    let changed: Vec<_> = updates.keys().cloned().collect();
    index.extend(updates);
    execute::choices(control, &index);
    store.record(&index, &changed)?;
    store.put_index(index);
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
        "scanned_bytes": scan.hashed_bytes,
        "manifest_bytes": sent.bytes,
        "manifest_records": sent.records,
    })));
    let blocked = |reason: &&Reason| matches!(reason, Reason::Blocked(_));
    let nothing = scan.hashed_bytes == 0 && sent.records == 0;
    Ok(Outcome {
        device,
        unresolved: skipped.values().filter(blocked).count(),
        idle: nothing.then(|| started.elapsed()),
    })
}
