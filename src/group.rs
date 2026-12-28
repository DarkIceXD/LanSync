//! The devices that share a folder. Each of them holds the whole list, so any
//! can invite or remove others, and the group outlives the loss of any device.
use crate::{control::Event, model::Author};
use anyhow::{Context, Result, ensure};
use data_encoding::HEXLOWER;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// Devices exchange both lists in every round, so they must not grow forever.
// Limiting additions means that a removal never has to fail.
const MAX_MEMBERS: usize = 64;
const MAX_ADDITIONS: usize = 880;
const MAX_NAME: usize = 64;

/// What a joining device tells the one that invited it.
#[derive(Clone, Serialize, Deserialize)]
pub struct Introduction {
    pub name: String,
    pub key: VerifyingKey,
}

/// A device of the group, vouched for by the one that invited it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub device: [u8; 32],
    pub name: String,
    key: VerifyingKey,
    inviter: [u8; 32],
    certificate: Signature,
}

fn statement(device: &[u8; 32], key: &VerifyingKey, name: &str) -> Vec<u8> {
    [device, key.as_bytes(), name.as_bytes()].concat()
}

impl Member {
    fn vouched_by(&self, inviter: &Member) -> bool {
        let statement = statement(&self.device, &self.key, &self.name);
        let verified = || inviter.key.verify_strict(&statement, &self.certificate);
        self.inviter == inviter.device && verified().is_ok()
    }
}

/// Makes a name safe to show, wherever it came from.
pub fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    match name.trim() {
        "" => "Unnamed device".into(),
        name => name.chars().take(MAX_NAME).collect(),
    }
}

/// The part of an identity that people compare and type.
pub fn short_id(device: &[u8; 32]) -> String {
    HEXLOWER.encode(&device[..4])
}

fn find<'a>(members: &'a [Member], device: &[u8; 32]) -> Option<&'a Member> {
    members.iter().find(|member| member.device == *device)
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Group {
    /// Lets the devices find and call each other. Removed devices still know
    /// it, so it never proves membership.
    pub secret: [u8; 32],
    pub members: Vec<Member>,
    /// The identities of former members. Their certificates stay valid, so
    /// only this keeps them out, and it never shrinks. To return, a removed
    /// device needs a new identity and invitation. Each comes with the members
    /// it invited that whoever removed it knew of, as only those stay.
    pub removed: BTreeMap<String, BTreeSet<String>>,
    /// The former members that let in someone who stays, as their keys prove that.
    #[serde(default)]
    pub former: Vec<Member>,
}

impl Group {
    /// Starts a group with its first device.
    pub fn found(device: [u8; 32], introduction: Introduction, signing: &SigningKey) -> Self {
        let mut group = Self {
            secret: rand::random(),
            members: Vec::new(),
            removed: BTreeMap::new(),
            former: Vec::new(),
        };
        group.add(device, introduction, device, signing);
        group
    }

    /// Adds a device on behalf of its inviter.
    pub fn add(
        &mut self,
        device: [u8; 32],
        introduction: Introduction,
        inviter: [u8; 32],
        signing: &SigningKey,
    ) {
        let Introduction { name, key } = introduction;
        let name = clean_name(&name);
        self.members.push(Member {
            certificate: signing.sign(&statement(&device, &key, &name)),
            device,
            name,
            key,
            inviter,
        });
    }

    pub fn ensure_room(&self) -> Result<()> {
        ensure!(
            self.members.len() < MAX_MEMBERS,
            "a group can have {MAX_MEMBERS} devices; remove one first"
        );
        ensure!(
            self.members.len() + self.removed.len() < MAX_ADDITIONS,
            "{MAX_ADDITIONS} devices joined this group over time; start a new one to add more"
        );
        Ok(())
    }

    pub fn find(&self, device: &[u8; 32]) -> Option<&Member> {
        find(&self.members, device)
    }

    fn known(&self) -> impl Iterator<Item = &Member> {
        self.members.iter().chain(&self.former)
    }

    pub fn name(&self, device: &[u8; 32]) -> String {
        self.find(device)
            .map_or_else(|| short_id(device), |member| member.name.clone())
    }

    /// The name of the member that file versions call `author`.
    pub fn author(&self, author: Author) -> Option<&str> {
        let member = |member: &&Member| Author::of(&member.device) == author;
        self.members.iter().find(member).map(|m| &*m.name)
    }

    pub fn removed(&self, device: &[u8; 32]) -> bool {
        self.removed.contains_key(&HEXLOWER.encode(device))
    }

    pub fn remove(&mut self, device: &[u8; 32]) {
        let invited = self.known().filter(|m| m.inviter == *device);
        let invited = invited.map(|m| HEXLOWER.encode(&m.device)).collect();
        let removed = self.removed.entry(HEXLOWER.encode(device));
        removed.or_insert(invited);
        self.expel();
    }

    // Whether a removed device let this one in without the remover's knowledge.
    // That it was removed does not reach it, so it can still hand out codes, also
    // through a device that it made up and calls removed.
    fn smuggled(&self, member: &Member) -> bool {
        if member.inviter == member.device {
            return false; // Nobody let in the first device.
        }
        let known = self.removed.get(&HEXLOWER.encode(&member.inviter));
        known.is_some_and(|known| {
            let inviter = find(&self.former, &member.inviter);
            !known.contains(&HEXLOWER.encode(&member.device))
                || inviter.is_some_and(|inviter| self.smuggled(inviter))
        })
    }

    // Drops and returns the members that are removed or smuggled in. The latter
    // count as removed too, so that whoever they invited has to go as well.
    fn expel(&mut self) -> Vec<Member> {
        let mut expelled = Vec::new();
        while let Some(index) = self
            .members
            .iter()
            .position(|member| self.removed(&member.device) || self.smuggled(member))
        {
            let member = self.members.remove(index);
            let removed = self.removed.entry(HEXLOWER.encode(&member.device));
            removed.or_default();
            self.former.push(member.clone());
            expelled.push(member);
        }
        // Both devices of a round come to the same lists, which stay short.
        while let Some(index) = self.former.iter().position(|former| {
            let mut others = self.known().filter(|m| m.device != former.device);
            !others.any(|member| member.inviter == former.device)
        }) {
            self.former.remove(index);
        }
        expelled
    }

    // Whether invitations lead from a member to this device. That lets it in
    // even if its inviter was lost before it could tell anyone else.
    fn vouches(&self, device: &[u8; 32], theirs: &[Member]) -> bool {
        let mut device = device;
        // Every step uses up an entry, unless the invitations form a loop.
        for _ in 0..=theirs.len() {
            if self.find(device).is_some() {
                return true;
            }
            if self.removed(device) {
                return false;
            }
            let Some(member) = find(theirs, device) else {
                return false;
            };
            // The next step verifies a key that only their list has.
            let inviter = self
                .find(&member.inviter)
                .or_else(|| find(theirs, &member.inviter));
            if !inviter.is_some_and(|inviter| member.vouched_by(inviter)) {
                return false;
            }
            device = &member.inviter;
        }
        false
    }

    /// Adopts what another device knows, once that device proves to be a
    /// member. Returns an event for every device that came or went.
    pub fn merge(&mut self, device: &[u8; 32], theirs: Group) -> Result<Vec<Event>> {
        ensure!(
            self.vouches(device, &theirs.members),
            "no device known here vouches for {}; sync with one that knows it, or invite it again",
            short_id(device)
        );
        for (device, known) in theirs.removed {
            // If several removed a device, all of them had to know whom it invited.
            let ours = self.removed.entry(device).or_insert_with(|| known.clone());
            ours.retain(|device| known.contains(device));
        }
        let before: BTreeSet<_> = self.members.iter().map(|m| m.device).collect();
        // Whoever is new needs a certificate from a device known here, which can
        // be a former one. Otherwise, a removed device could make up members.
        let mut new = [theirs.members, theirs.former].concat();
        new.retain(|member| self.known().all(|known| known.device != member.device));
        while let Some(index) = new.iter().position(|member| {
            let mut known = self.known();
            known.any(|inviter| member.vouched_by(inviter))
        }) {
            let member = new.remove(index);
            new.retain(|other| other.device != member.device);
            self.members.push(member);
        }
        let known = |member: &Member| before.contains(&member.device);
        let expelled = self.expel().into_iter().filter(known);
        let removed = expelled.map(|Member { name, .. }| Event::DeviceRemoved { name });
        let new = self.members.iter().filter(|member| !known(member));
        let added = new.map(|Member { name, .. }| Event::DeviceAdded { name: name.clone() });
        Ok(removed.chain(added).collect())
    }

    /// Finds a member by the start of its identity.
    pub fn by_id(&self, id: &str) -> Result<&Member> {
        let mut matches = self
            .members
            .iter()
            .filter(|member| HEXLOWER.encode(&member.device).starts_with(id));
        let member = matches
            .next()
            .context("no device of this group has that ID")?;
        ensure!(
            matches.next().is_none(),
            "several devices have an ID that starts with {id:?}"
        );
        Ok(member)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signing(device: u8) -> SigningKey {
        SigningKey::from_bytes(&[device; 32])
    }

    fn introduction(device: u8) -> Introduction {
        Introduction {
            name: format!("device {device}"),
            key: signing(device).verifying_key(),
        }
    }

    fn invite(group: &Group, inviter: u8, device: u8) -> Group {
        let mut group = group.clone();
        group.add(
            [device; 32],
            introduction(device),
            [inviter; 32],
            &signing(inviter),
        );
        group
    }

    fn active(group: &Group) -> Vec<u8> {
        let mut devices: Vec<_> = group.members.iter().map(|m| m.device[0]).collect();
        devices.sort();
        devices
    }

    #[test]
    fn a_chain_of_invitations_introduces_devices_the_group_never_met() -> Result<()> {
        let first = Group::found([1; 32], introduction(1), &signing(1));
        let second = invite(&first, 1, 2);
        let fourth = invite(&invite(&second, 2, 3), 3, 4);
        let mut known = second.clone();
        assert_eq!(known.merge(&[4; 32], fourth.clone())?.len(), 2);
        assert_eq!(active(&known), [1, 2, 3, 4]);
        assert!(known.merge(&[4; 32], fourth.clone())?.is_empty());

        // The inviter is what connects a device to the group.
        let mut stranger = Group::found([1; 32], introduction(9), &signing(9));
        stranger.add([4; 32], introduction(4), [1; 32], &signing(9));
        let looped = invite(&invite(&second, 5, 4), 4, 5);
        let claimed = invite(&second, 9, 4);
        let mut renamed = fourth.clone();
        renamed.members[3].name = "device 1".into();
        let mut rekeyed = fourth.clone();
        rekeyed.members[2].key = signing(9).verifying_key();
        rekeyed.members.pop();
        rekeyed.add([4; 32], introduction(4), [3; 32], &signing(9));
        let mut missing = fourth;
        missing.members.remove(2);
        for (device, theirs) in [
            (4, stranger),
            (4, looped),
            (4, claimed),
            (4, renamed),
            (4, rekeyed),
            (4, missing),
            (6, second.clone()),
        ] {
            let mut group = second.clone();
            assert!(group.merge(&[device; 32], theirs).is_err());
            assert_eq!(active(&group), [1, 2]);
        }
        Ok(())
    }

    #[test]
    fn a_removal_reaches_everyone_and_ends_the_right_to_invite() -> Result<()> {
        let first = Group::found([1; 32], introduction(1), &signing(1));
        let everyone = invite(&invite(&first, 1, 2), 2, 3);
        let mut remover = everyone.clone();
        remover.remove(&[2; 32]);
        // Those it invited before stay.
        assert_eq!(active(&remover), [1, 3]);
        let mut other = everyone.clone();
        assert_eq!(other.merge(&[1; 32], remover.clone())?.len(), 1);
        assert!(other == remover);
        // An outdated list does not bring it back.
        assert!(other.merge(&[3; 32], everyone.clone())?.is_empty());
        assert!(other == remover);
        // Nor do its certificate and those it issues now.
        let forged = invite(&everyone, 2, 4);
        for device in [2, 4] {
            assert!(other.merge(&[device; 32], forged.clone()).is_err());
        }
        assert!(other == remover);
        Ok(())
    }

    #[test]
    fn a_removed_device_cannot_let_others_in_through_those_that_have_not_heard() -> Result<()> {
        let first = Group::found([1; 32], introduction(1), &signing(1));
        let everyone = invite(&invite(&first, 1, 2), 2, 3);
        let mut remover = everyone.clone();
        remover.remove(&[2; 32]);
        // Device 3 lets in 4, which the removed one invited, and 5, which 4 did.
        let smuggled = invite(&invite(&everyone, 2, 4), 4, 5);
        let mut unaware = everyone.clone();
        assert_eq!(unaware.merge(&[4; 32], smuggled)?.len(), 2);
        assert_eq!(active(&unaware), [1, 2, 3, 4, 5]);
        let (mut here, mut there) = (remover.clone(), unaware.clone());
        assert!(here.merge(&[3; 32], unaware)?.is_empty());
        assert_eq!(there.merge(&[1; 32], remover)?.len(), 3);
        for group in [&here, &there] {
            assert_eq!(active(group), [1, 3]);
            assert!(group.removed(&[4; 32]) && group.removed(&[5; 32]));
        }
        assert!(here.removed == there.removed);
        // Someone who removes the device after it did that changes nothing.
        let mut late = invite(&everyone, 2, 4);
        late.remove(&[2; 32]);
        assert_eq!(active(&late), [1, 3, 4]);
        assert!(here.merge(&[3; 32], late.clone())?.is_empty());
        assert_eq!(late.merge(&[1; 32], here)?.len(), 1);
        assert_eq!(active(&late), [1, 3]);
        Ok(())
    }

    #[test]
    fn a_removed_device_cannot_make_up_members() -> Result<()> {
        let first = Group::found([1; 32], introduction(1), &signing(1));
        let everyone = invite(&invite(&first, 1, 2), 2, 3);
        let mut remover = everyone.clone();
        remover.remove(&[2; 32]);
        // Device 2 has no key but its own and those of devices it makes up.
        let mut forged = everyone.clone();
        forged.add([6; 32], introduction(6), [1; 32], &signing(2));
        // It can also claim that a device 7 did that and was removed since.
        let claim = |inviter: u8, key: u8| {
            let mut group = invite(&everyone, 7, 6);
            let mut made_up = everyone.clone();
            made_up.add([7; 32], introduction(7), [inviter; 32], &signing(key));
            group.former.extend(made_up.members.pop());
            let invited = BTreeSet::from([HEXLOWER.encode(&[6; 32])]);
            group.removed.insert(HEXLOWER.encode(&[7; 32]), invited);
            group
        };
        // Until device 3 hears of the removal, only the last one can convince it.
        for (theirs, convinced) in [
            (forged, false),
            (claim(1, 2), false),
            (claim(7, 7), false),
            (claim(2, 2), true),
        ] {
            let mut unaware = everyone.clone();
            unaware.merge(&[2; 32], theirs)?;
            assert_eq!(unaware.find(&[6; 32]).is_some(), convinced);
            let (mut here, mut there) = (remover.clone(), unaware.clone());
            here.merge(&[3; 32], unaware)?;
            there.merge(&[1; 32], remover.clone())?;
            assert_eq!((active(&here), active(&there)), (vec![1, 3], vec![1, 3]));
            assert!(here.removed == there.removed);
        }
        Ok(())
    }

    #[test]
    fn a_device_stays_after_all_who_led_to_it_were_removed() -> Result<()> {
        let first = Group::found([1; 32], introduction(1), &signing(1));
        let absent = invite(&first, 1, 5);
        let everyone = invite(&invite(&invite(&absent, 1, 2), 2, 4), 4, 3);
        let mut others = everyone.clone();
        for device in [4, 2, 1] {
            others.remove(&[device; 32]);
        }
        assert_eq!(active(&others), [3, 5]);
        for before in [&absent, &everyone] {
            let mut group = before.clone();
            group.merge(&[5; 32], others.clone())?;
            assert_eq!(active(&group), [3, 5]);
            assert!(group.removed == others.removed);
            let settled = group.clone();
            group.merge(&[5; 32], others.clone())?;
            assert!(group == settled);
        }
        // Nobody needs the keys of the former members any more.
        assert_eq!(others.former.len(), 3);
        others.remove(&[3; 32]);
        others.remove(&[5; 32]);
        assert!(others.former.is_empty());
        Ok(())
    }

    #[test]
    fn devices_invited_by_a_forgotten_one_need_an_introduction() -> Result<()> {
        let mut absent = Group::found([1; 32], introduction(1), &signing(1));
        absent = invite(&absent, 1, 5);
        let mut others = invite(&invite(&absent, 1, 2), 2, 3);
        others.remove(&[2; 32]);
        assert!(absent.merge(&[3; 32], others.clone()).is_err());
        assert_eq!(absent.merge(&[5; 32], others.clone())?.len(), 1);
        assert!(absent.merge(&[3; 32], others)?.is_empty());
        assert_eq!(active(&absent), [1, 3, 5]);
        Ok(())
    }

    #[test]
    fn both_lists_fit_a_record_and_removals_make_room() -> Result<()> {
        let fits = |record: Vec<u8>| record.len() <= 65535 - 16;
        let widest = Introduction {
            name: "\u{10ffff}".repeat(MAX_NAME + 1),
            key: signing(255).verifying_key(),
        };
        let mut group = Group::found([255; 32], widest.clone(), &signing(255));
        while group.ensure_room().is_ok() {
            group.add([255; 32], widest.clone(), [255; 32], &signing(255));
        }
        assert_eq!(group.members.len(), MAX_MEMBERS);
        assert!(fits(serde_json::to_vec(&Some((
            &group.secret,
            &group.members
        )))?));

        let mut group = Group::found([255; 32], widest.clone(), &signing(255));
        let mut added = 1u16;
        while group.ensure_room().is_ok() {
            let mut device = [0; 32];
            device[..2].copy_from_slice(&added.to_be_bytes());
            group.add(device, widest.clone(), [255; 32], &signing(255));
            group.remove(&device);
            added += 1;
        }
        assert_eq!(usize::from(added), MAX_ADDITIONS);
        assert_eq!(active(&group), [255]);
        // Devices that did not know of each other's additions can exceed the limit.
        for extra in 0..50 {
            group.remove(&[extra; 32]);
        }
        assert!(fits(serde_json::to_vec(&group.removed)?));
        Ok(())
    }

    #[test]
    fn names_and_ids_are_safe_to_show_and_type() {
        let mut group = Group::found([1; 32], introduction(1), &signing(1));
        for (device, name) in [(2, " \u{1b}[31mphone\n"), (3, "\n")] {
            let introduction = Introduction {
                name: name.into(),
                ..introduction(device)
            };
            group.add([device; 32], introduction, [1; 32], &signing(1));
        }
        let names: Vec<_> = group.members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["device 1", "[31mphone", "Unnamed device"]);
        assert_eq!(short_id(&[2; 32]), "02020202");
        assert_eq!(group.by_id("02020202").unwrap().device, [2; 32]);
        for id in ["", "0", "04", "2"] {
            assert!(group.by_id(id).is_err());
        }
        group.remove(&[2; 32]);
        assert!(group.by_id("02020202").is_err());
    }
}
