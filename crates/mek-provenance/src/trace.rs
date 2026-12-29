//! Runs of the real log, witness and receipts, checked against `docs/verification/Provenance.tla` by
//! `tlala trace` (`scripts/verify.sh trace`; docs/verification/provenance.md, "The code's runs").
//!
//! Each act below is one step of the spec's `Next`, or changes nothing. After each, [`World::write`] writes the
//! spec's variables as the code has them, and tlala looks for the step that leads there. So a log that takes
//! a proof twice, a receipt before its cosignature, or a witness that signs a rewritten log is named with
//! the line where the run strays.

use crate::key::SigningKey;
use crate::log::{Entry, Log};
use crate::proof::{Change, Notarization, Notarized, Statement};
use crate::record::{Edit, Signed};
use crate::witness::Witness;
use crate::{hex, merkle, sha256};
use mek_testkit::Scratch;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use tear_pbt::prelude::*;
use tear_pbt::property;
use tlala_trace::{Run, Value};

/// How many of each there are, as `Provenance.trace.cfg` has them: `c1`, `c2`; `r1` to `r4`; `a` to `c`.
const CHANGES: u8 = 2;
const RESPONSES: u8 = 4;
const LINES: [&str; 3] = ["a", "b", "c"];
/// `MaxRewrites` there.
const REWRITES: i32 = 3;

/// What proof a record comes with.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Proof {
    None,
    /// The notary's, of the response with this number, if the provider sent it.
    Of(u8),
    /// For the record's own call, signed by the user as a notary of their own.
    Stranger,
    /// The same with the notary's key on it.
    Forged,
}

#[derive(Clone, Debug)]
enum Act {
    /// The provider sends a response whose tool call writes a line.
    Send { response: u8, line: u8 },
    /// The user submits a record that names a call and a line, both perhaps a lie.
    Submit { change: u8, call: u8, line: u8, proof: Proof },
    /// The witness is asked to cosign the log.
    Cosign,
    /// The user asks for the receipt of an entry.
    Receipt(u8),
    /// mek restarts, and rebuilds its log from the stored records.
    Restart,
    /// A dishonest mek rebuilds its log without an entry.
    Rewrite(u8),
}

struct World {
    user: SigningKey,
    notary: SigningKey,
    log_key: Vec<u8>,
    log: Log,
    witness: Witness,
    /// Each response sent, with the line it writes and its proof.
    sent: BTreeMap<u8, (u8, String)>,
    /// The entries of the log that the witness last cosigned: it keeps their root alone.
    cosigned: Vec<Entry>,
    /// How many entries the log has a cosigned checkpoint of: none after it was made again.
    receipts_for: usize,
    /// The entry of each receipt given, by its index from 0.
    receipts: Vec<(u64, Entry)>,
    rewrites: i32,
    clock: u64,
}

fn call(n: u8) -> String {
    format!("toolu_{n}")
}

fn repository(n: u8) -> String {
    format!("tinkworks/c{n}")
}

fn content(line: u8) -> String {
    format!("{}\n", LINES[usize::from(line)])
}

fn statement(n: u8, line: u8) -> Statement {
    Statement {
        provider: "api.anthropic.com".into(),
        response: format!("msg_{n}"),
        tool: "Write".into(),
        tool_use_id: call(n),
        change: Change::Write { content: content(line) },
    }
}

/// The spec's `Entry` that a logged record is. A proven one names the response of the call that the record
/// names, and its line is the one its proof says that response wrote: `crate::label` applies that, and only if
/// the record's hashes agree. An unproven one names none, whatever it says, and its line is the one it says it wrote.
fn entry(e: &Entry) -> Value {
    let change = e.edit.repository.strip_prefix("tinkworks/").expect("made by repository()");
    let (rid, line) = if let Some(call) = &e.proven {
        let Change::Write { content } = &call.change else { panic!("only writes are sent") };
        (e.edit.tool_use_id.replace("toolu_", "r"), content.trim_end().to_owned())
    } else {
        let line = (0..).zip(LINES).find(|(i, _)| e.edit.after.as_deref() == Some(&hex(&sha256(content(*i).as_bytes()))));
        ("none".to_owned(), line.expect("a line of LINES").1.to_owned())
    };
    Value::record([("change", Value::model(change)), ("rid", Value::model(rid)), ("line", Value::model(line))])
}

impl World {
    fn new() -> World {
        let (user, notary) = (SigningKey::generate().expect("key").0, SigningKey::generate().expect("key").0);
        let (log_key, pkcs8) = SigningKey::generate().expect("key");
        let witness = Witness::new(SigningKey::generate().expect("key").0, "mek.test", log_key.public(), None);
        let mut world = World {
            log: Log::new("mek.test", log_key, Box::new(crate::proof::NoProvider), vec![], 0),
            log_key: pkcs8,
            user,
            notary,
            witness,
            sent: BTreeMap::new(),
            cosigned: Vec::new(),
            receipts_for: 0,
            receipts: Vec::new(),
            rewrites: 0,
            clock: 0,
        };
        world.rebuild(&[]);
        world
    }

    /// The log made again from stored records, as the server does at a start.
    fn rebuild(&mut self, entries: &[Entry]) {
        let key = SigningKey::from_pkcs8(&self.log_key).expect("a key");
        let verifier = Box::new(Notarized { notaries: vec![self.notary.public()] });
        self.log = Log::new("mek.test", key, verifier, vec![self.witness.public()], 1);
        self.receipts_for = 0;
        for e in entries {
            self.log.append(e.signed.clone(), e.arrived_ms).expect("a stored record");
        }
    }

    /// The spec says what may happen, and doing nothing always may. That a good proof counts, an honest log is
    /// cosigned and a cosigned entry gets its receipt, `submit`, `cosign` and `receipt` assert themselves.
    fn submit(&mut self, change: u8, named: u8, line: u8, proof: Proof) {
        let good = proof == Proof::Of(named) && self.sent.contains_key(&named);
        let used = self.log.entries().iter().any(|e| e.proven.is_some() && e.edit.tool_use_id == call(named));
        let proof = match proof {
            Proof::None => None,
            Proof::Of(n) => self.sent.get(&n).map(|(_, proof)| proof.clone()),
            Proof::Stranger => Some(Notarization::sign(&statement(named, line), &self.user).to_proof()),
            Proof::Forged => {
                let signed = Notarization::sign(&statement(named, line), &self.user);
                Some(Notarization { key: self.notary.public(), ..signed }.to_proof())
            }
        };
        let edit = Edit {
            repository: repository(change),
            base: "a".repeat(40),
            path: "f".into(),
            before: None,
            after: Some(hex(&sha256(content(line).as_bytes()))),
            tool: "Write".into(),
            tool_use_id: call(named),
            proof,
        };
        self.clock += 1;
        let logged = self.log.append(Signed::sign(&edit, &self.user), self.clock).expect("a well-formed record");
        assert!(logged.proven.is_some() || !good || used, "a good proof that no entry used counts");
    }

    fn cosign(&mut self) -> bool {
        let checkpoint = self.log.checkpoint();
        let from = self.witness.last().map_or(0, |(size, _)| size);
        // A log shorter than what the witness has can't prove that it extends it.
        let proof = self.log.consistency(from).unwrap_or_default();
        let extends = self.log.entries().starts_with(&self.cosigned);
        let cosignature = self.witness.cosign(&checkpoint, &proof);
        assert!(cosignature.is_ok() || !extends, "a log that extends the last one is cosigned");
        let Ok(cosignature) = cosignature else { return false };
        self.cosigned = self.log.entries().to_vec();
        assert!(self.log.witnessed(checkpoint, vec![cosignature]), "its own checkpoint, cosigned");
        self.receipts_for = self.cosigned.len();
        true
    }

    fn receipt(&mut self, index: u8) -> bool {
        let receipt = self.log.receipt(u64::from(index));
        assert!(receipt.is_ok() || usize::from(index) >= self.receipts_for, "a cosigned entry has a receipt");
        let Ok(receipt) = receipt else { return false };
        let entry = self.log.entries()[usize::from(index)].clone();
        assert!(receipt.verify(&entry.signed, &self.log.public(), &[self.witness.public()], 1), "a receipt that doesn't verify");
        assert_eq!(receipt.proven, entry.proven.is_some());
        self.receipts.push((receipt.index, entry));
        true
    }

    /// Takes `act`, and says what came of it: the labels that the test must reach.
    fn take(&mut self, act: &Act) -> &'static str {
        match *act {
            Act::Send { response, line } => {
                let new = !self.sent.contains_key(&response);
                if new {
                    let proof = Notarization::sign(&statement(response, line), &self.notary).to_proof();
                    self.sent.insert(response, (line, proof));
                }
                if new { "sent" } else { "sent before" }
            }
            Act::Submit { change, call, line, proof } => {
                self.submit(change, call, line, proof);
                let last = self.log.entries().last().expect("just logged");
                match (last.proven.is_some(), proof) {
                    (true, _) => "proven",
                    (false, Proof::Of(n)) if n == call && self.sent.contains_key(&n) => "proven before",
                    (false, _) => "unproven",
                }
            }
            Act::Cosign => {
                if self.cosign() {
                    "cosigned"
                } else {
                    "refused to cosign"
                }
            }
            Act::Receipt(index) => {
                if self.receipt(index) {
                    "receipt"
                } else {
                    "no receipt"
                }
            }
            Act::Restart => {
                let (entries, before) = (self.log.entries().to_vec(), self.log.checkpoint());
                self.rebuild(&entries);
                assert_eq!(self.log.checkpoint(), before);
                "restarted"
            }
            Act::Rewrite(k) => {
                let mut entries = self.log.entries().to_vec();
                if self.rewrites == REWRITES || usize::from(k) >= entries.len() {
                    return "nothing to rewrite";
                }
                let before = entries.clone();
                entries.remove(usize::from(k));
                self.rebuild(&entries);
                // Without the entry that a proof backed, a later one with the same proof is proven when the log is
                // made again. The spec's `Rewrite` leaves the others as they are, so such a run is left out.
                if self.log.entries().iter().zip(&entries).any(|(now, was)| now.proven != was.proven) {
                    self.rebuild(&before);
                    return "a rewrite that proves another";
                }
                self.rewrites += 1;
                "rewritten"
            }
        }
    }

    /// The spec's variables.
    fn write(&self, run: &mut Run<impl std::io::Write>) {
        // The witness itself keeps a size and a root: they must be those of the entries written for it.
        if let Some((size, root)) = self.witness.last() {
            let leaves: Vec<_> = self.cosigned.iter().map(|e| e.leaf).collect();
            assert_eq!((size, root), (leaves.len() as u64, merkle::root(&leaves)), "the log that was cosigned");
        }
        let log = |entries: &[Entry]| Value::Seq(entries.iter().map(entry).collect());
        let sent = self.sent.iter().map(|(n, (line, _))| {
            Value::record([("id", Value::model(format!("r{n}"))), ("line", Value::model(LINES[usize::from(*line)]))])
        });
        let receipts = self.receipts.iter().map(|(i, e)| Value::record([("idx", Value::Int(i128::from(*i) + 1)), ("entry", entry(e))]));
        run.state(&[
            ("sent", Value::set(sent)),
            ("log", log(self.log.entries())),
            ("wview", log(&self.cosigned)),
            ("receipts", Value::set(receipts)),
            ("rewrites", Value::Int(i128::from(self.rewrites))),
        ])
        .expect("a state");
    }
}

/// Takes the acts and writes the run to `path`: what came of each, once.
fn run(acts: &[Act], path: &Path) -> BTreeSet<&'static str> {
    let mut run = Run::create(path).expect("a file for the run");
    let mut world = World::new();
    world.write(&mut run);
    let mut seen = BTreeSet::new();
    for act in acts {
        seen.insert(world.take(act));
        world.write(&mut run);
    }
    seen
}

fn acts() -> Gen<Vec<Act>> {
    let responses = || gens::u8_range(1..=RESPONSES);
    let line = || gens::u8_range(0..=2);
    let act = gens::frequency([
        (4, gens::tuple((responses(), line())).map(|(response, line)| Act::Send { response, line })),
        (
            8,
            gens::tuple((gens::u8_range(1..=CHANGES), responses(), line(), gens::u8_range(0..=11))).map(|(change, call, line, p)| {
                let proof = match p {
                    0 => Proof::None,
                    1 => Proof::Forged,
                    2 => Proof::Of(call % RESPONSES + 1),
                    3 => Proof::Stranger,
                    _ => Proof::Of(call),
                };
                Act::Submit { change, call, line, proof }
            }),
        ),
        (4, gens::constant(Act::Cosign)),
        (5, gens::u8_range(0..=5).map(Act::Receipt)),
        (1, gens::constant(Act::Restart)),
        (2, gens::u8_range(0..=5).map(Act::Rewrite)),
    ]);
    gens::vec(act, 10..=40)
}

/// Needs the `tlala` that `TLALA` names, so it is ignored: `scripts/verify.sh trace` and a step of CI run it.
#[test]
#[ignore = "needs tlala: scripts/verify.sh trace"]
fn the_logs_runs_keep_to_the_spec() {
    let tlala = std::env::var_os("TLALA").expect("TLALA names the tlala to check with");
    let spec = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("../../docs/verification/Provenance.tla");
    let scratch = Scratch::new("provenance-trace");
    let path = scratch.path().join("run.ndjson");
    property(acts(), |cx, acts: Vec<Act>| {
        for label in run(&acts, &path) {
            cx.collect(label);
        }
        #[expect(clippy::disallowed_methods, reason = "a checker that runs once and starts nothing itself")]
        let out = Command::new(&tlala)
            .arg("trace")
            .args([&spec, &path])
            .arg("--config")
            .arg(spec.with_extension("trace.cfg"))
            .output()
            .expect("TLALA runs");
        prop_assert!(
            out.status.success(),
            "tlala trace: {}\n{}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    })
    .cover("proven", 25.0)
    .cover("proven before", 8.0)
    .cover("unproven", 50.0)
    .cover("cosigned", 50.0)
    .cover("refused to cosign", 4.0)
    .cover("receipt", 15.0)
    .cover("rewritten", 15.0)
    .cover("restarted", 20.0)
    .check();
}
