//! Convert invitation history to group clocks on the same pinned channel.
use super::manifest;
use crate::{
    files::Tree,
    model::{Clock, Entry, Manifest, VersionSource, MAX_PATHS},
    profile::{Config, Membership},
    store::Store,
    wire::Channel,
};
use anyhow::{ensure, Context, Result};
use data_encoding::HEXLOWER;

pub(super) struct Creator {
    pub slot: usize,
    pub group: Manifest,
}

pub(super) fn enroll(
    ch: &mut Channel,
    config: &mut Config,
    store: &Store,
    tree: &Tree,
    legacy: Manifest,
    creator: Option<Creator>,
) -> Result<()> {
    let membership = if let Some(creator) = &creator {
        let remote = config
            .pairing_mut(creator.slot)
            .peer
            .context("missing pinned identity")?;
        let membership = config.enroll(&remote)?;
        ch.write_json(&membership)?;
        membership
    } else {
        let membership: Membership = ch.read_json()?;
        membership.verify(&config.identity(), &membership.certificate)?;
        membership
    };
    let id = HEXLOWER.encode(&config.identity());
    let history = store.group_history();
    if let Some(Creator { mut group, .. }) = creator {
        let mut common = Manifest::new();
        // This joining device may never have seen a file the creator deleted.
        // Include that deletion so it can reach previously enrolled offline peers.
        for (path, known) in &mut group {
            if legacy.contains_key(path) {
                continue;
            }
            if known.hash.is_some() {
                if config.group_generation != tree.generation || !tree.absent(path)? {
                    continue;
                }
                known.hash = None;
                known.clock.tick(VersionSource::Group(&id))?;
            }
            common.insert(path.clone(), known.clone());
        }
        for (path, previous) in legacy {
            let known = group.get(&path);
            let mut clock = known
                .map(|e| e.clock.clone())
                .unwrap_or_else(|| Clock::empty(VersionSource::Group(&id)));
            if known.is_none_or(|e| e.hash != previous.hash) {
                clock.tick(VersionSource::Group(&id))?;
            }
            let entry = Entry {
                clock,
                hash: previous.hash,
            };
            group.insert(path.clone(), entry.clone());
            common.insert(path, entry);
        }
        ensure!(
            group.len() <= MAX_PATHS,
            "enrollment history exceeds {MAX_PATHS} paths"
        );
        history.checkpoint(&group)?;
        manifest::send(ch, &common)?;
        ensure!(
            ch.read_json::<String>()? == "enrolled",
            "incomplete enrollment"
        );
    } else {
        let mut common = manifest::receive(ch, true)?;
        let mut group = Manifest::new();
        for (path, previous) in legacy {
            let clock = match common.remove(&path) {
                Some(shared) if previous.hash == shared.hash => shared.clock,
                _ => {
                    let mut clock = Clock::empty(VersionSource::Group(&id));
                    clock.tick(VersionSource::Group(&id))?;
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
        ensure!(
            group.len() <= MAX_PATHS,
            "enrollment history exceeds {MAX_PATHS} paths"
        );
        history.checkpoint(&group)?;
        config.group_generation = tree.generation;
        config.membership = Some(membership);
        store.save_config(config)?;
        ch.write_json(&"enrolled")?;
    }
    Ok(())
}
