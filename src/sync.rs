use crate::{
    files::{check_path, Tree, MAX_PATHS},
    state::{
        compile_rules, valid_hash, Clock, Config, Entry, History, Manifest, Membership, Side, Store,
    },
    wire::{Channel, Session, CHUNK},
};
use anyhow::{ensure, Context, Result};
use data_encoding::HEXLOWER;
use globset::GlobSet;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
};

struct Rules {
    host: GlobSet,
    guest: GlobSet,
}
impl Rules {
    fn new(side: Side, local: GlobSet, remote: GlobSet) -> Self {
        if side == Side::Host {
            Self {
                host: local,
                guest: remote,
            }
        } else {
            Self {
                host: remote,
                guest: local,
            }
        }
    }
    fn matches(&self, path: &str) -> (bool, bool) {
        (self.host.is_match(path), self.guest.is_match(path))
    }
}
fn snapshot(
    tree: &Tree,
    history: &History,
    side: Side,
    rules: &Rules,
    recovering: bool,
    member: Option<&str>,
    excluded: &[GlobSet],
) -> Result<(Manifest, Manifest)> {
    let found = tree.scan()?;
    let before: Manifest = history.index()?;
    let mut index = Manifest::new();
    let mut outbox = Manifest::new();
    let skip = |path: &str| excluded.iter().any(|set| set.is_match(path));
    for (path, previous) in &before {
        let matches = rules.matches(path);
        let receiving_push = matches == (side == Side::Guest, side == Side::Host);
        if skip(path) || (member.is_some() && receiving_push) {
            // Other group links may use this path for two-way sync. Keep their
            // baseline even if this session omits it or receives it as a push.
            if !recovering || previous.hash.is_none() || found.contains_key(path) {
                index.insert(path.clone(), previous.clone());
            }
            continue;
        }
        if matches != (false, false) {
            continue;
        }
        let mut entry = previous.clone();
        if entry.hash.is_some() && !found.contains_key(path) {
            ensure!(
                tree.absent(path)
                    .with_context(|| format!("checking missing file {path:?}"))?,
                "folder changed during scan"
            );
            if recovering {
                // A missing root lost these local copies. Let the peer supply them.
                continue;
            }
            entry.hash = None;
            entry.clock.tick(side, member)?;
        }
        index.insert(path.clone(), entry);
    }
    for (path, hash) in found {
        if skip(&path) {
            continue;
        }
        if rules.matches(&path) != (false, false) {
            outbox.insert(
                path,
                Entry {
                    clock: Clock::default(),
                    hash: Some(hash),
                },
            );
            continue;
        }
        let entry = index.entry(path).or_insert_with(|| Entry {
            clock: Clock::empty(member),
            hash: None,
        });
        if entry.hash.as_ref() != Some(&hash) {
            entry.hash = Some(hash);
            entry.clock.tick(side, member)?;
        }
    }
    let mut manifest = index.clone();
    manifest.retain(|path, _| !skip(path) && rules.matches(path) == (false, false));
    manifest.append(&mut outbox);
    ensure!(
        index.len().max(manifest.len()) <= MAX_PATHS,
        "file history exceeds {MAX_PATHS} paths"
    );
    if index != before {
        history.checkpoint(&index)?;
    }
    Ok((index, manifest))
}

fn send_manifest(ch: &mut Channel, manifest: &Manifest) -> Result<()> {
    for item in manifest {
        ch.write_json(&Some(item))?;
    }
    ch.write_json(&Option::<(String, Entry)>::None)
}
fn recv_manifest(
    ch: &mut Channel,
    rules: &Rules,
    group: bool,
    excluded: &[GlobSet],
) -> Result<Manifest> {
    let mut manifest = Manifest::new();
    let mut path_bytes = 0;
    let mut wire_bytes = 0;
    loop {
        let record = ch.recv()?;
        wire_bytes += record.len();
        ensure!(
            wire_bytes <= 128 * 1024 * 1024,
            "peer manifest exceeds byte limit"
        );
        let Some((path, entry)) = serde_json::from_slice::<Option<(String, Entry)>>(record)? else {
            break;
        };
        check_path(&path)?;
        ensure!(
            !excluded.iter().any(|set| set.is_match(&path)),
            "unexpected one-way delivery path"
        );
        path_bytes += path.len();
        ensure!(
            manifest.len() < MAX_PATHS && path_bytes <= 64 * 1024 * 1024,
            "peer manifest exceeds limit"
        );
        ensure!(
            entry.hash.as_ref().is_none_or(|h| valid_hash(h)),
            "invalid file digest"
        );
        if rules.matches(&path) == (false, false) {
            ensure!(entry.clock.valid(group), "unversioned sync record");
        } else {
            ensure!(
                entry.clock == Clock::default() && entry.hash.is_some(),
                "invalid push record"
            );
        }
        ensure!(
            manifest.insert(path, entry).is_none(),
            "duplicate manifest path"
        );
    }
    Ok(manifest)
}

#[derive(Debug, PartialEq)]
enum Action {
    Nothing,
    Merge(Clock),
    Transfer(Side, bool),
    Conflict(&'static str),
}
fn action(rules: (bool, bool), host: &Entry, guest: &Entry) -> Action {
    let from = match rules {
        (true, true) => return Action::Conflict("both devices have a push rule for this path"),
        (true, false) => Some((Side::Host, host, guest)),
        (false, true) => Some((Side::Guest, guest, host)),
        (false, false) => None,
    };
    if let Some((side, source, dest)) = from {
        if source.hash.is_none() {
            return Action::Nothing;
        }
        if dest.hash.is_some() && source.hash != dest.hash {
            return Action::Conflict("push destination contains different bytes");
        }
        return Action::Transfer(side, true);
    }
    let joined = host.clock.join(&guest.clock);
    if host.hash == guest.hash {
        return Action::Merge(joined);
    }
    match (joined == host.clock, joined == guest.clock) {
        (true, false) => Action::Transfer(Side::Host, false),
        (false, true) => Action::Transfer(Side::Guest, false),
        _ => Action::Conflict("both devices changed this path independently"),
    }
}

// Every authenticated receipt names the operation as well as the content it committed.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Receipt {
    path: String,
    entry: Entry,
    push: bool,
}

fn send_bytes(ch: &mut Channel, tree: &Tree, path: &str) -> Result<()> {
    let mut file = tree.read(path)?;
    let mut buf = vec![0; CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ch.send(&buf[..n])?;
    }
    ch.send(&[])
}
fn receive_bytes(
    ch: &mut Channel,
    tree: &Tree,
    path: &str,
    hash: &str,
    previous: Option<&str>,
) -> Result<()> {
    let mut incoming = tree.incoming(path)?;
    let mut digest = Sha256::new();
    loop {
        let bytes = ch.recv()?;
        if bytes.is_empty() {
            break;
        }
        ensure!(bytes.len() <= CHUNK, "invalid file chunk");
        incoming.file.write_all(bytes)?;
        digest.update(bytes);
    }
    ensure!(
        HEXLOWER.encode(&digest.finalize()) == hash,
        "file changed during transmission; retrying on the next scan"
    );
    incoming.commit(previous)
}

#[derive(Serialize, Deserialize)]
struct Delivery {
    hash: String,
    acknowledged: BTreeSet<usize>,
}

// A host outbox retains the source until each enrolled guest has acknowledged
// the same bytes. Keep receipts across rounds, including interrupted rounds.
struct HostOutbox<'a> {
    history: History<'a>,
    pending: BTreeMap<String, Delivery>,
    slot: usize,
    peers: usize,
    changed: bool,
}

impl<'a> HostOutbox<'a> {
    fn open(
        store: &'a Store,
        rules: &Rules,
        local: &mut Manifest,
        slot: usize,
        peers: usize,
    ) -> Result<Self> {
        let history = store.deliveries();
        let mut pending: BTreeMap<String, Delivery> = history.index()?;
        let before = pending.len();
        pending.retain(|path, delivery| {
            rules.host.is_match(path)
                && local.get(path).and_then(|e| e.hash.as_ref()) == Some(&delivery.hash)
        });
        if pending.len() != before {
            history.checkpoint(&pending)?;
        }
        for (path, delivery) in &pending {
            if delivery.acknowledged.contains(&slot) && !rules.guest.is_match(path) {
                local.remove(path);
            }
        }
        Ok(Self {
            history,
            pending,
            slot,
            peers,
            changed: false,
        })
    }

    fn acknowledge(&mut self, path: &str, hash: &str) -> Result<bool> {
        let delivery = self
            .pending
            .entry(path.to_owned())
            .or_insert_with(|| Delivery {
                hash: hash.to_owned(),
                acknowledged: BTreeSet::new(),
            });
        delivery.acknowledged.insert(self.slot);
        self.changed = true;
        if delivery.acknowledged.len() < self.peers {
            self.history.append_change(path, Some(delivery))?;
            return Ok(false);
        }
        // Retire this delivery before unlinking so a new file at the same
        // path starts with no receipts, even when its bytes are identical.
        self.history.append_change(path, None::<&Delivery>)?;
        self.pending.remove(path);
        Ok(true)
    }
}

struct Round<'a> {
    ch: &'a mut Channel,
    tree: &'a Tree,
    history: History<'a>,
    outbox: Option<HostOutbox<'a>>,
    index: Manifest,
    changed: bool,
    side: Side,
}
impl Round<'_> {
    fn transfer(
        &mut self,
        path: &str,
        from: Side,
        push: bool,
        source: &Entry,
        dest: &Entry,
    ) -> Result<()> {
        let receipt = Receipt {
            path: path.to_owned(),
            entry: source.clone(),
            push,
        };
        if from == self.side {
            if source.hash.is_some() && source.hash != dest.hash {
                send_bytes(self.ch, self.tree, path)?;
            }
            ensure!(
                self.ch.read_json::<Receipt>()? == receipt,
                "unexpected delivery receipt"
            );
            if push {
                let hash = source.hash.as_deref().context("missing push digest")?;
                let complete = match &mut self.outbox {
                    Some(outbox) => outbox.acknowledge(path, hash)?,
                    None => true,
                };
                if complete {
                    self.tree.discard(path, hash)?;
                    eprintln!("Delivered and removed {path:?}.");
                } else {
                    eprintln!("Delivered {path:?} to one guest; awaiting other receipts.");
                }
            }
        } else {
            match source.hash.as_deref() {
                Some(hash) if source.hash == dest.hash => self.tree.verify_durable(path, hash)?,
                Some(hash) => receive_bytes(self.ch, self.tree, path, hash, dest.hash.as_deref())?,
                None => self.tree.discard(
                    path,
                    dest.hash.as_deref().context("missing previous digest")?,
                )?,
            }
            if !push {
                self.index.insert(path.to_owned(), source.clone());
                self.history.append_change(path, Some(source))?;
                self.changed = true;
            }
            self.ch.write_json(&receipt)?;
            eprintln!(
                "{} {path:?}.",
                if source.hash.is_some() {
                    "Received"
                } else {
                    "Removed"
                }
            );
        }
        Ok(())
    }
}

pub fn sync(
    ch: &mut Channel,
    config: &mut Config,
    store: &Store,
    tree: &Tree,
    side: Side,
    session: &Session,
) -> Result<usize> {
    let guest = side == Side::Guest;
    let (slot, group) = match session {
        Session::Invitation(slot) => (Some(*slot), false),
        Session::Group(key) => (
            config.pairings().position(|pair| pair.peer == Some(*key)),
            true,
        ),
    };
    ensure!(
        config.side != Side::Host || slot.is_some(),
        "member has no invitation record"
    );
    ch.write_json(&config.push)?;
    let remote: Vec<String> = ch.read_json()?;
    let rules = Rules::new(side, compile_rules(&config.push)?, compile_rules(&remote)?);
    let mut excluded = Vec::new();
    if slot.is_none() {
        // Push receipts belong to the original sender/recipient relationship.
        // Suppress both devices' outboxes and either copy of the creator rules.
        ch.write_json(&config.creator_push)?;
        excluded.extend([
            compile_rules(&config.creator_push)?,
            compile_rules(&ch.read_json::<Vec<String>>()?)?,
            compile_rules(&config.push)?,
            compile_rules(&remote)?,
        ]);
    } else if group && config.side == Side::Guest && config.creator_push != remote {
        config.creator_push = remote;
        store.save("config.json", config)?;
    }
    let member = group.then(|| HEXLOWER.encode(&config.identity()));
    let (history, generation) = if group {
        (store.group_history(), &mut config.group_generation)
    } else {
        let slot = slot.expect("invitation slot");
        (
            store.peer_history(slot),
            &mut config.pairing_mut(slot).folder_generation,
        )
    };
    let recovering = *generation != tree.generation;
    let (index, mut local) = snapshot(
        tree,
        &history,
        side,
        &rules,
        recovering,
        member.as_deref(),
        &excluded,
    )?;
    if recovering {
        *generation = tree.generation;
        store.save("config.json", config)?;
    }
    let peers = config.peer_count();
    let outbox = if config.side == Side::Host && peers > 1 {
        Some(HostOutbox::open(
            store,
            &rules,
            &mut local,
            slot.context("missing delivery recipient")?,
            peers,
        )?)
    } else {
        None
    };
    let remote = if guest {
        send_manifest(ch, &local)?;
        recv_manifest(ch, &rules, group, &excluded)?
    } else {
        let remote = recv_manifest(ch, &rules, group, &excluded)?;
        send_manifest(ch, &local)?;
        remote
    };
    let (host, guest) = if guest {
        (&remote, &local)
    } else {
        (&local, &remote)
    };
    let paths: BTreeSet<_> = host.keys().chain(guest.keys()).collect();
    let missing = Entry {
        clock: Clock::empty(member.as_deref()),
        hash: None,
    };
    let mut round = Round {
        ch,
        tree,
        history,
        outbox,
        index,
        changed: false,
        side,
    };
    let mut conflicts = 0;
    for path in paths {
        let h = host.get(path).unwrap_or(&missing);
        let g = guest.get(path).unwrap_or(&missing);
        match action(rules.matches(path), h, g) {
            Action::Transfer(from, push) => {
                let (src, dst) = if from == Side::Host { (h, g) } else { (g, h) };
                round
                    .transfer(path, from, push, src, dst)
                    .with_context(|| format!("syncing {path:?}"))?;
            }
            Action::Merge(clock) => {
                if local.get(path).is_none_or(|e| e.clock != clock) {
                    round.index.insert(
                        path.clone(),
                        Entry {
                            clock,
                            hash: h.hash.clone(),
                        },
                    );
                    round.changed = true;
                }
            }
            Action::Conflict(reason) => {
                eprintln!("Conflict at {path:?}: {reason}.");
                conflicts += 1;
            }
            Action::Nothing => (),
        }
    }
    if round.changed {
        round.history.checkpoint(&round.index)?;
    }
    if let Some(outbox) = round.outbox.filter(|o| o.changed) {
        outbox.history.checkpoint(&outbox.pending)?;
    }
    round.ch.write_json(&"complete")?;
    ensure!(
        round.ch.read_json::<String>()? == "complete",
        "incomplete sync round"
    );
    if let Session::Invitation(slot) = session {
        enroll(round.ch, config, store, *slot, tree, &rules, round.index)?;
    }
    Ok(conflicts)
}

// An older engine closes the connection after the normal completion receipt.
// Two upgraded engines use the same pinned channel to establish a common
// group clock, including tombstones, before switching to group sessions.
fn enroll(
    ch: &mut Channel,
    config: &mut Config,
    store: &Store,
    slot: usize,
    tree: &Tree,
    rules: &Rules,
    legacy: Manifest,
) -> Result<()> {
    let creator = config.side == Side::Host;
    let request = "group enrollment v1";
    let membership = if creator {
        let Some(message) = optional_enrollment(ch.read_json::<String>())? else {
            return Ok(());
        };
        ensure!(message == request, "unexpected enrollment request");
        let remote = config
            .pairing_mut(slot)
            .peer
            .context("missing pinned identity")?;
        let membership = config.enroll(&remote)?;
        ch.write_json(&(&membership, &config.push))?;
        membership
    } else {
        if optional_enrollment(ch.write_json(&request))?.is_none() {
            return Ok(());
        }
        let Some((membership, rules)) =
            optional_enrollment(ch.read_json::<(Membership, Vec<String>)>())?
        else {
            return Ok(());
        };
        membership.verify(&config.identity(), &membership.certificate)?;
        compile_rules(&rules)?;
        config.creator_push = rules;
        membership
    };
    let id = HEXLOWER.encode(&config.identity());
    let history = store.group_history();
    if creator {
        let mut group: Manifest = history.index()?;
        let mut common = Manifest::new();
        // This joining device may never have seen a file the creator deleted.
        // Include that deletion so it can reach previously enrolled offline peers.
        for (path, known) in &mut group {
            if legacy.contains_key(path) || rules.matches(path) != (false, false) {
                continue;
            }
            if known.hash.is_some() {
                if config.group_generation != tree.generation || !tree.absent(path)? {
                    continue;
                }
                known.hash = None;
                known.clock.tick(config.side, Some(&id))?;
            }
            common.insert(path.clone(), known.clone());
        }
        for (path, previous) in legacy {
            let known = group.get(&path);
            let mut clock = known
                .map(|e| e.clock.clone())
                .unwrap_or_else(|| Clock::empty(Some(&id)));
            if known.is_none_or(|e| e.hash != previous.hash) {
                clock.tick(config.side, Some(&id))?;
            }
            let entry = Entry {
                clock,
                hash: previous.hash,
            };
            group.insert(path.clone(), entry.clone());
            common.insert(path, entry);
        }
        history.checkpoint(&group)?;
        send_manifest(ch, &common)?;
        ensure!(
            ch.read_json::<String>()? == "enrolled",
            "incomplete enrollment"
        );
    } else {
        let rules = Rules::new(config.side, GlobSet::empty(), GlobSet::empty());
        let mut common = recv_manifest(ch, &rules, true, &[])?;
        let mut group = Manifest::new();
        for (path, previous) in legacy {
            let clock = match common.remove(&path) {
                Some(shared) if previous.hash == shared.hash => shared.clock,
                _ => {
                    let mut clock = Clock::empty(Some(&id));
                    clock.tick(config.side, Some(&id))?;
                    clock
                }
            };
            group.insert(
                path,
                Entry {
                    clock,
                    hash: previous.hash,
                },
            );
        }
        group.extend(common.into_iter().filter(|(_, entry)| entry.hash.is_none()));
        history.checkpoint(&group)?;
        config.group_generation = tree.generation;
        config.membership = Some(membership);
        store.save("config.json", config)?;
        ch.write_json(&"enrolled")?;
    }
    Ok(())
}

fn optional_enrollment<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e)
            if e.downcast_ref::<std::io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                )
            }) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
