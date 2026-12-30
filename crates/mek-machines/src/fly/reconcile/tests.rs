//! The reconcile against a fake Fly that keeps its volumes and machines, so a test reads what is left.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method};
use mek_core::clock::{Fake, lock};
use serde_json::json;

use super::super::{Answer, FlyProvider, Http, Template};
use crate::money::Size;
use crate::provider::{Job, Pool, Provider, Wait};
use crate::slots::{self, Slots};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Vol {
    id: String,
    name: String,
    gb: u32,
    attached: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Mach {
    id: String,
    slot: Option<String>,
    state: String,
    volume: Option<String>,
    /// Its [`slots::BAZEL_KEY`].
    bazel: Option<String>,
}

/// What the next call does: answers, fails with a 500, or gets no answer after or before it took effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    Error,
    LostAfter,
    LostBefore,
}

#[derive(Debug, Default)]
struct World {
    volumes: Vec<Vol>,
    machines: Vec<Mach>,
    faults: VecDeque<Fault>,
    /// Each destroy that took effect, in order: `machine <id>` or `volume <id>`.
    destroyed: Vec<String>,
    /// A volume destroy Fly would refuse: still attached to a machine.
    refused_attached: bool,
    next: u32,
}

impl World {
    fn new_id(&mut self, prefix: &str) -> String {
        self.next = self.next.saturating_add(1);
        format!("{prefix}{:04}", self.next)
    }

    fn volume_json(v: &Vol) -> serde_json::Value {
        json!({ "id": v.id, "name": v.name, "state": "created", "size_gb": v.gb, "attached_machine_id": v.attached })
    }

    fn machine_json(m: &Mach) -> serde_json::Value {
        let mut config = json!({ "metadata": {}, "image": "registry.fly.io/simee-runners@sha256:ab" });
        if let Some(slot) = &m.slot {
            config["metadata"][slots::SLOT_KEY] = json!(slot);
        }
        if let Some(holds) = &m.bazel {
            config["metadata"][slots::BAZEL_KEY] = json!(holds);
        }
        if let Some(v) = &m.volume {
            config["mounts"] = json!([{ "volume": v, "path": slots::MOUNT }]);
        }
        json!({ "id": m.id, "state": m.state, "instance_id": "01HMVX", "config": config })
    }

    /// Handles `method` on `path` (below the app), with `body`.
    fn handle(&mut self, method: &Method, path: &str, body: Option<&serde_json::Value>) -> (u16, serde_json::Value) {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        match (method.as_str(), parts.as_slice()) {
            ("GET", ["volumes"]) => (200, json!(self.volumes.iter().map(Self::volume_json).collect::<Vec<_>>())),
            ("POST", ["volumes"]) => {
                let body = body.expect("a volume's body");
                let v = Vol {
                    id: self.new_id("vol_"),
                    name: body["name"].as_str().expect("name").to_owned(),
                    gb: u32::try_from(body["size_gb"].as_u64().expect("size")).expect("fits"),
                    attached: None,
                };
                let answer = Self::volume_json(&v);
                self.volumes.push(v);
                (200, answer)
            }
            ("DELETE", ["volumes", id]) => {
                let Some(i) = self.volumes.iter().position(|v| v.id == *id) else { return (404, json!({})) };
                if self.volumes[i].attached.is_some() {
                    self.refused_attached = true;
                    return (412, json!({ "error": "volume is attached" }));
                }
                self.volumes.remove(i);
                self.destroyed.push(format!("volume {id}"));
                (200, json!({}))
            }
            ("GET", ["machines"]) => {
                let wanted = query.strip_prefix(&format!("metadata.{}=", slots::SLOT_KEY));
                let list: Vec<_> =
                    self.machines.iter().filter(|m| wanted.is_none_or(|w| m.slot.as_deref() == Some(w))).map(Self::machine_json).collect();
                (200, json!(list))
            }
            ("POST", ["machines"]) => {
                let config = &body.expect("a machine's body")["config"];
                let volume = config["mounts"][0]["volume"].as_str().map(str::to_owned);
                let id = self.new_id("m");
                if let Some(v) = volume.as_ref().and_then(|v| self.volumes.iter_mut().find(|x| x.id == *v)) {
                    v.attached = Some(id.clone());
                }
                let slot = config["metadata"][slots::SLOT_KEY].as_str().map(str::to_owned);
                let bazel = config["metadata"][slots::BAZEL_KEY].as_str().map(str::to_owned);
                let m = Mach { id, slot, state: "started".to_owned(), volume, bazel };
                let answer = Self::machine_json(&m);
                self.machines.push(m);
                (200, answer)
            }
            ("POST", ["machines", id, rest @ ..]) => {
                let Some(m) = self.machines.iter_mut().find(|m| m.id == *id) else { return (404, json!({})) };
                match rest {
                    [] => {
                        let config = &body.expect("a machine's body")["config"];
                        m.bazel = config["metadata"][slots::BAZEL_KEY].as_str().map(str::to_owned);
                    }
                    ["start"] => "started".clone_into(&mut m.state),
                    ["stop"] => "stopped".clone_into(&mut m.state),
                    ["metadata", key] if *key == slots::BAZEL_KEY => {
                        m.bazel = body.and_then(|b| b["value"].as_str()).map(str::to_owned);
                    }
                    other => panic!("the fake Fly has no {other:?}"),
                }
                (200, Self::machine_json(m))
            }
            ("DELETE", ["machines", id]) => {
                let Some(i) = self.machines.iter().position(|m| m.id == *id) else { return (404, json!({})) };
                if self.machines[i].state != "stopped" {
                    return (412, json!({ "error": "machine is not stopped" }));
                }
                let m = self.machines.remove(i);
                for v in self.volumes.iter_mut().filter(|v| v.attached.as_deref() == Some(m.id.as_str())) {
                    v.attached = None;
                }
                self.destroyed.push(format!("machine {id}"));
                (200, json!({}))
            }
            other => panic!("the fake Fly has no {other:?}"),
        }
    }
}

#[derive(Clone, Default)]
struct FakeFly(Arc<Mutex<World>>);

impl Http for FakeFly {
    fn send(
        &self,
        method: Method,
        url: &str,
        _headers: &[(HeaderName, HeaderValue)],
        body: Option<Bytes>,
    ) -> impl Future<Output = Result<Answer, String>> + Send {
        let path = url.strip_prefix("https://api.machines.dev/v1/apps/mek-machines/").expect("the app's API").to_owned();
        let body: Option<serde_json::Value> = body.map(|b| serde_json::from_slice(&b).expect("json"));
        let mut world = lock(&self.0);
        let fault = world.faults.pop_front().unwrap_or(Fault::None);
        let answer = match fault {
            Fault::LostBefore => Err("timed out".to_owned()),
            Fault::Error => Ok(Answer { status: 500, body: Bytes::from_static(b"{}") }),
            Fault::None | Fault::LostAfter => {
                let (status, answer) = world.handle(&method, &path, body.as_ref());
                if fault == Fault::LostAfter {
                    Err("timed out".to_owned())
                } else {
                    Ok(Answer { status, body: Bytes::from(answer.to_string()) })
                }
            }
        };
        std::future::ready(answer)
    }
}

fn provider(fly: &FakeFly, plan: &str) -> (FlyProvider<FakeFly>, Arc<Slots>) {
    let template = Template {
        image: "registry.fly.io/simee-runners@sha256:ab".to_owned(),
        region: "iad".to_owned(),
        entrypoint: Vec::new(),
        cmd: Vec::new(),
    };
    let clock = Arc::new(Fake::at_unix(1_766_000_000));
    let slots = Arc::new(Slots::new(slots::parse(plan).expect("plan")));
    let p = FlyProvider::new(fly.clone(), clock, "mek-machines", "FlyV1 fm2_secret", template).expect("config").with_slots(slots.clone());
    (p, slots)
}

fn job(id: &str) -> Job {
    Job {
        id: id.to_owned(),
        size: Size::PERFORMANCE_8X,
        time_limit: Duration::from_mins(10),
        env: Vec::new(),
        pool: Some(Pool { repo: "o/r".to_owned(), kind: String::new(), wait: Wait::Never }),
    }
}

/// Slot `n` of `o/r` on Fly: a volume of `gb` and, unless `state` is `None`, a machine on it.
fn put(fly: &FakeFly, n: u8, gb: u32, state: Option<&str>) -> (String, Option<String>) {
    let mut w = lock(&fly.0);
    let name = slots::name("o/r", n);
    let vol = w.new_id("vol_");
    let machine = state.map(|state| {
        let id = w.new_id("m");
        w.machines.push(Mach { id: id.clone(), slot: Some(name.clone()), state: state.to_owned(), volume: Some(vol.clone()), bazel: None });
        id
    });
    w.volumes.push(Vol { id: vol.clone(), name: slots::volume(&name), gb, attached: machine.clone() });
    (vol, machine)
}

/// Each machine on Fly stopped, as after its job.
fn stop_all(fly: &FakeFly) {
    for m in &mut lock(&fly.0).machines {
        "stopped".clone_into(&mut m.state);
    }
}

fn sizes(fly: &FakeFly) -> Vec<(String, u32)> {
    let mut v: Vec<_> = lock(&fly.0).volumes.iter().map(|v| (v.name.clone(), v.gb)).collect();
    v.sort();
    v
}

/// A restart of mek learns which slot holds Bazel's output base from the slots' machines, destroying or not.
#[tokio::test]
async fn which_slot_holds_bazels_output_base_outlasts_a_restart() {
    let of_kind = |id: &str, kind: &str| {
        let mut job = job(id);
        job.pool.as_mut().expect("a pool").kind = kind.to_owned();
        job
    };
    let fly = FakeFly::default();
    let (p, _) = provider(&fly, "o/r=3:50");
    let bazel = p.start(&of_kind("a", "bazel")).await.expect("on a slot");
    let labels = || lock(&fly.0).machines.iter().map(|m| m.bazel.clone()).collect::<Vec<_>>();
    assert_eq!(labels(), [Some("1".to_owned())], "from its start: it may end in a later mek");
    p.note_output_base(&bazel, true);
    p.stop(&bazel).await.expect("stopped");

    for destroys in [false, true] {
        let (p, slots) = provider(&fly, "o/r=3:50");
        if destroys { p.reconcile().await } else { p.slot_volumes().await }.expect("read");
        assert_eq!(slots.holds_bazel("o/r", 2), Some(true));
        assert_eq!(slots.take_for("o/r", "lint").map(|t| t.n), Some(0), "a cargo job keeps off it");
        assert_eq!(slots.take_for("o/r", "bazel").map(|t| t.n), Some(2));
    }

    // A job placed before the machines were read keeps what the machine says.
    let (p, slots) = provider(&fly, "o/r=3:50");
    let held: Vec<_> = (0..2).filter_map(|n| slots.hold("o/r", n)).collect();
    let cargo = p.start(&of_kind("b", "lint")).await.expect("the slot that is left");
    assert_eq!((cargo.clone(), slots.holds_bazel("o/r", 2)), (bazel, Some(true)));
    assert_eq!(labels(), [Some("1".to_owned())], "the update kept it");
    // It dropped the output base for room: the machine says so from then on.
    p.note_output_base(&cargo, false);
    p.stop(&cargo).await.expect("stopped");
    assert_eq!(labels(), [Some("0".to_owned())]);
    for taken in &held {
        slots.release(taken, false);
    }
    let (p, slots) = provider(&fly, "o/r=3:50");
    p.slot_volumes().await.expect("read");
    assert_eq!(slots.holds_bazel("o/r", 2), Some(false));
}

/// A slot whose volume is destroyed for its size holds nothing.
#[tokio::test]
async fn a_replaced_volume_holds_no_output_base() {
    let fly = FakeFly::default();
    put(&fly, 0, 100, Some("stopped"));
    "1".clone_into(lock(&fly.0).machines[0].bazel.get_or_insert_default());
    let (p, slots) = provider(&fly, "o/r=1:50");
    let done = p.reconcile().await.expect("reconciled");
    assert_eq!(done.volumes.len(), 1, "{done:?}");
    assert_eq!(slots.holds_bazel("o/r", 0), None);
}

/// #541: simee's slots were planned at 2 of 100 GB, then 4 of 50 GB, and the 100 GB volumes stayed and cost on.
#[tokio::test]
async fn mixed_slot_sizes_on_fly_are_reconciled_to_the_plan_541() {
    let fly = FakeFly::default();
    let (p, _) = provider(&fly, "o/r=2:100");
    for id in ["a", "b"] {
        p.start(&job(id)).await.expect("on a slot");
    }
    stop_all(&fly);
    assert_eq!(sizes(&fly).iter().map(|(_, gb)| *gb).collect::<Vec<_>>(), [100, 100]);

    let (p, _) = provider(&fly, "o/r=4:50");
    let done = p.reconcile().await.expect("reconciled");
    assert_eq!((done.machines.len(), done.volumes.len()), (2, 2), "{done:?}");
    assert!(done.left.is_empty() && done.failed.is_empty(), "{done:?}");
    for id in ["c", "d", "e", "f"] {
        p.start(&job(id)).await.expect("on a slot");
    }
    let want: Vec<(String, u32)> = {
        let mut v: Vec<_> = (0..4).map(|n| (slots::volume(&slots::name("o/r", n)), 50)).collect();
        v.sort();
        v
    };
    assert_eq!(sizes(&fly), want, "four volumes of 50 GB, the 100 GB ones gone");
    assert!(!lock(&fly.0).refused_attached);
    // Booked at once for what the plan makes again, not $0 until the next start (review of #545).
    let plans = slots::parse("o/r=4:50").expect("plan");
    assert_eq!(slots::monthly_held(&plans, &done.left, "o"), crate::money::Cents(3_000), "200 GB at $0.15");
}

/// #541's tests, each with a plan that names a repository (review of #545).
#[tokio::test]
async fn a_lower_count_destroys_the_slots_past_it_machine_first() {
    let fly = FakeFly::default();
    let kept = put(&fly, 0, 10, Some("stopped"));
    let one = put(&fly, 1, 10, Some("stopped"));
    let two = put(&fly, 2, 10, None);
    let (p, _) = provider(&fly, "o/r=1:10");
    let done = p.reconcile().await.expect("reconciled");
    let destroyed = lock(&fly.0).destroyed.clone();
    assert_eq!(destroyed, [format!("machine {}", one.1.clone().expect("m")), format!("volume {}", one.0), format!("volume {}", two.0)]);
    assert_eq!(done.left, [(slots::volume(&slots::name("o/r", 0)), 10)]);
    assert!(lock(&fly.0).volumes.iter().any(|v| v.id == kept.0));
    let again = p.reconcile().await.expect("again");
    assert!(again.machines.is_empty() && again.volumes.is_empty(), "nothing left to do: {again:?}");
}

#[tokio::test]
async fn a_held_slot_and_a_running_machine_are_never_destroyed() {
    let fly = FakeFly::default();
    put(&fly, 0, 100, Some("stopped"));
    put(&fly, 1, 100, Some("started"));
    put(&fly, 2, 100, Some("stopping"));
    let (p, slots) = provider(&fly, "o/r=2:50");
    let held = slots.take("o/r").expect("slot 0");
    let done = p.reconcile().await.expect("reconciled");
    assert!(lock(&fly.0).destroyed.is_empty(), "{done:?}");
    let mut why: Vec<&str> = done.kept.iter().map(|(_, why)| *why).collect();
    why.sort_unstable();
    assert_eq!(why, ["a job holds it", "its machine isn't stopped", "its machine isn't stopped"]);
    assert_eq!(done.left.len(), 3, "all still booked");
    slots.release(&held, false);
}

#[tokio::test]
async fn a_volume_or_machine_mek_didnt_name_is_never_touched() {
    let fly = FakeFly::default();
    {
        let mut w = lock(&fly.0);
        for name in ["data", "mek_cache", "mek_F0985D381EA2_0", "mek_f0985d381ea2_01", "mek_f0985d381ea2"] {
            w.volumes.push(Vol { id: format!("vol_{}", name.len()), name: name.to_owned(), gb: 100, attached: None });
        }
        w.machines.push(Mach {
            id: "m1".to_owned(),
            slot: Some("custom".to_owned()),
            state: "stopped".to_owned(),
            volume: None,
            bazel: None,
        });
        w.machines.push(Mach { id: "m2".to_owned(), slot: None, state: "stopped".to_owned(), volume: None, bazel: None });
        // The spares keep their pool, whatever their count.
        let spare = slots::name(super::SPARE_POOL, 7);
        w.machines.push(Mach { id: "m3".to_owned(), slot: Some(spare), state: "stopped".to_owned(), volume: None, bazel: None });
    }
    let (p, _) = provider(&fly, "o/r=1:10");
    let done = p.reconcile().await.expect("reconciled");
    assert!(lock(&fly.0).destroyed.is_empty(), "{done:?}");
    assert!(done.left.is_empty(), "none of them is a slot's: {done:?}");
}

/// Review of #545: a job that must have a slot isn't stuck on one of another size while a slot of the plan's is free.
#[tokio::test(start_paused = true)]
async fn a_must_job_takes_the_free_slot_of_the_plans_size_not_the_wrong_one_again() {
    let fly = FakeFly::default();
    let (_, wrong) = put(&fly, 0, 100, Some("stopped"));
    put(&fly, 1, 50, None);
    let (p, slots) = provider(&fly, "o/r=2:50");
    p.slot_volumes().await.expect("listed");
    let mut must = job("a");
    must.pool = Some(Pool { repo: "o/r".to_owned(), kind: "bazel".to_owned(), wait: Wait::Always });
    let id = p.start(&must).await.expect("on slot 1");
    let w = lock(&fly.0);
    let on = w.machines.iter().find(|m| m.id == id.0).expect("its machine");
    assert_eq!(on.slot.as_deref(), Some(slots::name("o/r", 1).as_str()), "{:?}", w.machines);
    assert_eq!(w.machines.iter().find(|m| Some(&m.id) == wrong.as_ref()).map(|m| m.state.as_str()), Some("stopped"));
    assert_eq!(w.machines.len(), 2, "no clean machine: {:?}", w.machines);
    drop(w);
    assert_eq!(slots.take("o/r").map(|t| t.n), Some(0), "slot 0 given back");
}

/// Review of #545: an unset, empty or `","` `MEK_MACHINE_SLOTS` is a plan of no repository, never "keep no slot".
#[tokio::test]
async fn a_plan_of_no_repository_destroys_nothing() {
    for plan in ["", ",", " , "] {
        let fly = FakeFly::default();
        put(&fly, 0, 100, Some("stopped"));
        put(&fly, 1, 50, None);
        let (p, _) = provider(&fly, plan);
        let done = p.reconcile().await.expect("listed");
        assert!(lock(&fly.0).destroyed.is_empty(), "{plan:?}: {done:?}");
        assert_eq!(done.left.len(), 2, "{plan:?}: both still on Fly and listed");
    }
}

/// Review of #545: when the server doesn't reconcile (`MEK_BOXES` unset, say), it only lists, so no slot or box goes.
#[tokio::test]
async fn listing_the_slot_volumes_destroys_nothing() {
    let fly = FakeFly::default();
    put(&fly, 0, 100, Some("stopped"));
    put(&fly, 3, 50, None);
    let (p, _) = provider(&fly, "o/r=1:50");
    let done = p.slot_volumes().await.expect("listed");
    assert!(lock(&fly.0).destroyed.is_empty() && done.machines.is_empty() && done.volumes.is_empty(), "{done:?}");
    assert_eq!(done.left.len(), 2);
}

/// Review of #545: a slot a job held at the reconcile, or one the server only listed, keeps its machine on a volume of
/// the old size; no later job runs on it until the next start replaces both.
#[tokio::test]
async fn a_job_takes_no_slot_whose_machine_is_on_a_volume_of_another_size() {
    for destroys in [true, false] {
        let fly = FakeFly::default();
        let (_, machine) = put(&fly, 0, 100, Some("stopped"));
        let (p, slots) = provider(&fly, "o/r=1:50");
        let held = slots.hold("o/r", 0).expect("slot 0");
        let done = if destroys { p.reconcile().await } else { p.slot_volumes().await }.expect("reconciled");
        assert!(lock(&fly.0).destroyed.is_empty(), "{done:?}");
        slots.release(&held, true);
        p.start(&job("a")).await.expect("a clean machine");
        let w = lock(&fly.0);
        assert_eq!(w.machines.len(), 2, "destroys: {destroys}");
        let slot = w.machines.iter().find(|m| Some(&m.id) == machine.as_ref()).expect("the slot's machine");
        assert_eq!(slot.state, "stopped", "not started on the 100 GB volume");
        assert!(w.machines.iter().any(|m| m.slot.is_none()), "the job ran on a clean machine");
        drop(w);
        assert!(slots.take("o/r").is_some(), "the slot was given back");
    }
}

#[tokio::test]
async fn no_new_volume_passes_the_cap() {
    let fly = FakeFly::default();
    let (p, _) = provider(&fly, "o/r=2:50");
    let p = p.with_volume_cap(Some(60));
    p.start(&job("a")).await.expect("on a slot");
    p.start(&job("b")).await.expect("a clean machine");
    let w = lock(&fly.0);
    assert_eq!(w.volumes.iter().map(|v| v.gb).collect::<Vec<_>>(), [50], "a second would make 100 GB, over 60");
    assert_eq!(w.machines.iter().filter(|m| m.slot.is_none()).count(), 1);
}

mod model {
    use tear_pbt::prelude::*;
    use tear_pbt::property;

    use super::*;

    /// One slot on Fly before the reconcile: its repository (0 or 1), number, volume size, its machine's state
    /// (none, stopped, started), and whether a job holds it.
    type Slot = (u8, u8, u32, u8, bool);

    /// Whatever is on Fly, whatever the plan, and whichever calls fail or lose their answer: the reconcile destroys
    /// nothing of a held slot, of a machine that isn't stopped, or a volume still attached; and a second run with no
    /// failures leaves only the plan's volumes at the plan's size, but for those it must keep, and a third does nothing.
    #[test]
    fn a_reconcile_that_failed_halfway_finishes_on_the_next() {
        let slot = gens::tuple((
            gens::u8_range(0..=1),
            gens::u8_range(0..=3),
            gens::one_of(vec![gens::constant(10_u32), gens::constant(20)]),
            gens::u8_range(0..=2),
            gens::bool(),
        ));
        let plan = gens::tuple((gens::u8_range(0..=4), gens::one_of(vec![gens::constant(10_u32), gens::constant(20)])));
        let fault = gens::frequency([
            (6, gens::constant(Fault::None)),
            (1, gens::constant(Fault::Error)),
            (1, gens::constant(Fault::LostAfter)),
            (1, gens::constant(Fault::LostBefore)),
        ]);
        let input = gens::tuple((gens::vec(slot, 0..=8), plan, gens::vec(fault, 0..=16)));
        property(input, |_cx, (on_fly, (count, gb), faults): (Vec<Slot>, (u8, u32), Vec<Fault>)| -> Result<(), String> {
            let rt = tokio::runtime::Builder::new_current_thread().build().map_err(|e| e.to_string())?;
            rt.block_on(async {
                let repos = ["o/r", "o/gone"];
                let fly = FakeFly::default();
                // A count of 0 is a plan of no repository: nothing may be destroyed (review of #545).
                let plan = if count == 0 { String::new() } else { format!("o/r={count}:{gb}") };
                let (p, slots) = provider(&fly, &plan);
                let mut protected = std::collections::BTreeSet::new();
                let mut seen = std::collections::BTreeSet::new();
                let mut holds = Vec::new();
                for (repo, n, size, state, held) in on_fly {
                    let name = slots::name(repos[usize::from(repo)], n);
                    if !seen.insert(name.clone()) {
                        continue;
                    }
                    let mut w = lock(&fly.0);
                    let vol = w.new_id("vol_");
                    let state = ["", "stopped", "started"][usize::from(state)];
                    let machine = (!state.is_empty()).then(|| w.new_id("m"));
                    if let Some(id) = &machine {
                        w.machines.push(Mach {
                            id: id.clone(),
                            slot: Some(name.clone()),
                            state: state.to_owned(),
                            volume: Some(vol.clone()),
                            bazel: None,
                        });
                    }
                    w.volumes.push(Vol { id: vol, name: slots::volume(&name), gb: size, attached: machine });
                    drop(w);
                    let hold = if held && repo == 0 { slots.hold("o/r", n) } else { None };
                    if hold.is_some() || state == "started" {
                        protected.insert(slots::volume(&name));
                    }
                    holds.extend(hold);
                }
                let before = lock(&fly.0).volumes.clone();
                let protected_machines: Vec<String> = lock(&fly.0)
                    .machines
                    .iter()
                    .filter(|m| m.volume.as_ref().is_some_and(|v| before.iter().any(|b| &b.id == v && protected.contains(&b.name))))
                    .map(|m| m.id.clone())
                    .collect();
                lock(&fly.0).faults = faults.into();
                let _ = p.reconcile().await;
                lock(&fly.0).faults.clear();
                let done = p.reconcile().await.map_err(|e| e.to_string())?;
                let (refused_attached, machines, volumes) = {
                    let w = lock(&fly.0);
                    (w.refused_attached, w.machines.clone(), w.volumes.clone())
                };
                prop_assert!(!refused_attached, "a volume was destroyed before its machine");
                for id in &protected_machines {
                    prop_assert!(machines.iter().any(|m| &m.id == id), "machine {id} of a held or running slot was destroyed");
                }
                if count == 0 {
                    prop_assert_eq!(&volumes, &before, "a plan of no repository destroyed something");
                }
                for v in volumes.iter().filter(|_| count > 0) {
                    let wanted = (0..count).any(|n| slots::volume(&slots::name("o/r", n)) == v.name) && v.gb == gb;
                    prop_assert!(wanted || protected.contains(&v.name), "{v:?} is left: {done:?}");
                }
                for b in before.iter().filter(|b| protected.contains(&b.name)) {
                    prop_assert!(volumes.contains(b), "{b:?} of a held or running slot was destroyed");
                }
                let mut left = done.left.clone();
                left.sort();
                let mut on_fly: Vec<_> = volumes.iter().map(|v| (v.name.clone(), v.gb)).collect();
                on_fly.sort();
                prop_assert_eq!(left, on_fly, "what is booked is what is on Fly");
                let third = p.reconcile().await.map_err(|e| e.to_string())?;
                prop_assert!(third.machines.is_empty() && third.volumes.is_empty() && third.failed.is_empty(), "{third:?}");
                for h in &holds {
                    slots.release(h, false);
                }
                Ok(())
            })
        })
        .check();
    }
}
