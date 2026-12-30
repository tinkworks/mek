//! The reconcile at start ([#541](https://github.com/tinkworks/mek/issues/541)): the slot volumes on Fly made to
//! match the plan, so a slot dropped from it or resized doesn't keep costing.
//!
//! [`FlyProvider::reconcile`] lists the app's volumes named `mek_<12 hex>_<n>` and its machines whose `mek_slot` is
//! `<12 hex>_<n>`, the spares' left out (they keep their pool). Then, slot by slot:
//!
//! - A slot no plan has (`n` past its repository's count, or a hash of no repository with a plan): its machines are
//!   destroyed, then its volumes.
//! - A slot of the plan whose volume is of another size: the slot is held, so no job takes it meanwhile, the machines
//!   on the wrong volume are destroyed, then that volume, and the next job makes both again at the plan's size. Fly
//!   can't shrink a volume.
//!
//! A plan of no repository destroys nothing: an unset or lost `MEK_MACHINE_SLOTS` isn't "keep no slot" (and the server
//! runs the reconcile only when `MEK_MACHINE_SLOTS` and `MEK_BOXES` both name a repository).
//!
//! It never touches a slot a job holds, a machine that isn't stopped, a volume attached to a machine it didn't destroy,
//! or a volume or machine with another name. Each destroy is one call that a 404 answers as done, and a volume goes
//! only once each of its slot's machines is gone, so a reconcile that failed halfway leaves nothing a second run can't
//! finish: that one destroys what is left.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::{BTreeMap, BTreeSet};

use super::{FlyProvider, Http, Machine, Method, ProviderError, SPARE_POOL, Volume, check_id};
use crate::provider::MachineId;
use crate::slots;
use mek_core::clock::lock;

/// What a reconcile did, and the slot volumes left on Fly.
#[derive(Debug, Default)]
pub struct Reconciled {
    /// The machines it destroyed.
    pub machines: Vec<String>,
    /// The volumes it destroyed.
    pub volumes: Vec<String>,
    /// The slots it left as they were though they don't match the plan, each with why.
    pub kept: Vec<(String, &'static str)>,
    /// What failed, by slot; the next start tries again.
    pub failed: Vec<(String, ProviderError)>,
    /// The slot volumes on Fly after it, by name with their GB: what is booked ([`slots::monthly_held`]). A volume
    /// whose destroy got no answer is counted, as it may be there.
    pub left: Vec<(String, u32)>,
}

impl<H: Http> FlyProvider<H> {
    /// Destroys the slots the plan dropped and the volumes of another size than the plan's (the module's doc).
    /// Without slots, or with a plan of no repository, it destroys nothing and only lists the volumes, for
    /// [`Reconciled::left`]: an empty plan never means "keep no slot".
    ///
    /// # Errors
    /// When the volumes or the machines can't be listed: nothing was destroyed.
    pub async fn reconcile(&self) -> Result<Reconciled, ProviderError> {
        self.reconciled(true).await
    }

    /// The slot volumes on Fly ([`Reconciled::left`]), with nothing destroyed.
    ///
    /// # Errors
    /// When the volumes can't be listed.
    pub async fn slot_volumes(&self) -> Result<Reconciled, ProviderError> {
        self.reconciled(false).await
    }

    async fn reconciled(&self, destroys: bool) -> Result<Reconciled, ProviderError> {
        let volumes: Vec<Volume> = self.volumes().await?.into_iter().filter(|v| slots::of_volume(&v.name).is_some()).collect();
        let mut done = Reconciled::default();
        if let Some(slots) = self.slots.as_ref().filter(|s| !s.plans().is_empty()) {
            match self.slot_machines().await {
                Ok(machines) => {
                    restore(slots, &machines);
                    if destroys {
                        self.reconcile_slots(slots, &volumes, &machines, &mut done).await;
                    }
                }
                Err(e) if destroys => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %e, "couldn't list the slots' machines: what they hold isn't known until a job ends on each");
                }
            }
        }
        let gone: BTreeSet<&str> = done.volumes.iter().map(String::as_str).collect();
        done.left = volumes.iter().filter(|v| !gone.contains(v.id.as_str())).map(|v| (v.name.clone(), v.size_gb)).collect();
        // What is left of another size than the plan's (a job held it, its machine ran, or nothing was destroyed): no job
        // starts on its machine until the next start replaces it.
        if let Some(slots) = &self.slots {
            let planned = planned(slots);
            let wrong = done
                .left
                .iter()
                .filter_map(|(volume, gb)| {
                    let name = slots::of_volume(volume)?;
                    planned.get(name).is_some_and(|(_, _, want)| want != gb).then(|| name.to_owned())
                })
                .collect();
            *lock(&self.wrong_size) = wrong;
        }
        Ok(done)
    }

    async fn reconcile_slots(&self, slots: &slots::Slots, volumes: &[Volume], machines: &[Machine], done: &mut Reconciled) {
        let planned = planned(slots);
        let names: BTreeSet<&str> = volumes
            .iter()
            .filter_map(|v| slots::of_volume(&v.name))
            .chain(machines.iter().filter_map(|m| m.metadata(slots::SLOT_KEY)))
            .collect();
        for name in names {
            let of_slot: Vec<&Volume> = volumes.iter().filter(|v| slots::of_volume(&v.name) == Some(name)).collect();
            let on_slot: Vec<&Machine> = machines.iter().filter(|m| m.metadata(slots::SLOT_KEY) == Some(name)).collect();
            match planned.get(name) {
                None => self.clear(name, &on_slot, &of_slot, done).await,
                Some((repo, n, gb)) => {
                    let wrong: Vec<&Volume> = of_slot.into_iter().filter(|v| v.size_gb != *gb).collect();
                    if wrong.is_empty() {
                        continue;
                    }
                    let Some(taken) = slots.hold(repo, *n) else {
                        done.kept.push((name.to_owned(), "a job holds it"));
                        continue;
                    };
                    let on_wrong: Vec<&Machine> =
                        on_slot.into_iter().filter(|m| m.volume().is_some_and(|id| wrong.iter().any(|v| v.id == id))).collect();
                    let before = done.volumes.len();
                    self.clear(name, &on_wrong, &wrong, done).await;
                    if done.volumes.len() > before {
                        slots.emptied(&taken);
                    }
                    slots.release(&taken, true);
                }
            }
        }
    }

    /// Destroys `machines`, then `volumes`, of slot `name`; nothing when one of the machines isn't stopped.
    async fn clear(&self, name: &str, machines: &[&Machine], volumes: &[&Volume], done: &mut Reconciled) {
        if machines.iter().any(|m| m.state != "stopped") {
            done.kept.push((name.to_owned(), "its machine isn't stopped"));
            return;
        }
        let mut destroyed = BTreeSet::new();
        for m in machines {
            let id = MachineId(m.id.clone());
            // A job's start or the sweep has the machine: leave it to them.
            let gate = self.gate(&id);
            let Ok(_gate) = gate.try_lock_owned() else {
                done.kept.push((name.to_owned(), "its machine is being started or stopped"));
                return;
            };
            match self.destroy_machine(&id).await {
                Ok(()) => {
                    tracing::info!(slot = name, machine = %id, "destroyed a slot's machine the plan doesn't keep");
                    destroyed.insert(m.id.as_str());
                    done.machines.push(m.id.clone());
                }
                Err(e) => {
                    done.failed.push((name.to_owned(), e));
                    return;
                }
            }
        }
        for v in volumes {
            if v.attached_machine_id.as_deref().is_some_and(|m| !m.is_empty() && !destroyed.contains(m)) {
                done.kept.push((name.to_owned(), "its volume is attached to another machine"));
                continue;
            }
            match self.destroy_volume(&v.id).await {
                Ok(()) => {
                    tracing::info!(slot = name, volume = %v.id, size_gb = v.size_gb, "destroyed a slot volume the plan doesn't keep");
                    done.volumes.push(v.id.clone());
                }
                Err(e) => done.failed.push((name.to_owned(), e)),
            }
        }
    }

    /// The app's machines of a slot named as [`slots::name`] names one, the spares' left out, that aren't destroyed.
    async fn slot_machines(&self) -> Result<Vec<Machine>, ProviderError> {
        let a = self.call(Method::GET, "", None).await?;
        if a.status != 200 {
            return Err(ProviderError::Failed(format!("listing machines answered {}", a.status)));
        }
        let list: Vec<Machine> = super::parse(&a.body)?;
        let spare = slots::name(SPARE_POOL, 0);
        let spare = slots::parse_name(&spare).map(|(hex, _)| hex.to_owned());
        Ok(list
            .into_iter()
            .filter(|m| !m.state.starts_with("destroy"))
            .filter(|m| m.metadata(slots::SLOT_KEY).and_then(slots::parse_name).is_some_and(|(hex, _)| Some(hex) != spare.as_deref()))
            .collect())
    }

    /// Destroys stopped machine `id`; one Fly no longer has is done. Never forced: Fly refuses one that runs.
    async fn destroy_machine(&self, id: &MachineId) -> Result<(), ProviderError> {
        check_id(id)?;
        let a = self.call(Method::DELETE, &format!("/{id}"), None).await?;
        match a.status {
            200 | 404 => Ok(()),
            s => Err(ProviderError::Failed(format!("destroying machine {id} answered {s}{}", super::reason(&a.body)))),
        }
    }

    /// Destroys volume `id`; one Fly no longer has is done.
    async fn destroy_volume(&self, id: &str) -> Result<(), ProviderError> {
        if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(ProviderError::Failed(format!("not a volume id: {id:?}")));
        }
        let a = self.send(Method::DELETE, &format!("volumes/{id}"), None).await?;
        match a.status {
            200 | 404 => Ok(()),
            s => Err(ProviderError::Failed(format!("destroying volume {id} answered {s}{}", super::reason(&a.body)))),
        }
    }
}

/// Tells `slots` what the machines of `machines` say their slots hold.
fn restore(slots: &slots::Slots, machines: &[Machine]) {
    let planned = planned(slots);
    for m in machines {
        if let Some((repo, n, _)) = m.metadata(slots::SLOT_KEY).and_then(|name| planned.get(name))
            && let Some(holds) = m.output_base()
        {
            slots.restore(repo, *n, holds);
        }
    }
}

/// Each slot of the plan by name, with its repository, number and size.
fn planned(slots: &slots::Slots) -> BTreeMap<String, (String, u8, u32)> {
    slots.plans().iter().flat_map(|(repo, plan)| (0..plan.count).map(move |n| (slots::name(repo, n), (repo.clone(), n, plan.gb)))).collect()
}

#[cfg(test)]
mod tests;
