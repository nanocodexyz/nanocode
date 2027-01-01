use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Serialize, Serializer, de};

use crate::sim::{Mutation, mutated};
use crate::{
    Entry, EventId, Fold, Rejection, Task, TaskId, access, intent, messages, mirror, retain, steer,
    watch,
};

pub const MAGIC: &[u8; 8] = b"NCFOLD\x00\x01";
const THREADS_FROM_EVENTS: usize = 1024;
const THREADS_FROM_BYTES: usize = 1 << 20;
const SECTIONS: [&str; 10] = [
    "head", "tasks", "seen", "entries", "access", "mirror", "said", "steers", "intents", "retain",
];
const SECTIONS_BEFORE_RETAIN: usize = 9;

pub type Error = serde_json::Error;

fn fail<T>(message: impl fmt::Display) -> Result<T, Error> {
    Err(de::Error::custom(message))
}

struct Pairs<'a, K, V>(&'a BTreeMap<K, V>);

impl<K: Serialize, V: Serialize> Serialize for Pairs<'_, K, V> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.0)
    }
}

fn map<K: Ord, V>(pairs: Vec<(K, V)>) -> BTreeMap<K, V> {
    pairs.into_iter().collect()
}

type Head = (
    u64,
    u64,
    Vec<(TaskId, BTreeSet<TaskId>)>,
    Vec<(TaskId, BTreeSet<TaskId>)>,
    BTreeSet<TaskId>,
    Vec<(String, BTreeMap<String, BTreeSet<TaskId>>)>,
    watch::Marks,
);

enum Part {
    Head(Head),
    Tasks(Vec<(TaskId, Box<Task>)>),
    Seen(Vec<(EventId, Result<u64, Rejection>)>),
    Entries(Vec<Entry>),
    Access(access::Access),
    Mirror(mirror::Mirror),
    Said(messages::Said),
    Steers(steer::Steers),
    Intents(intent::Intents),
    Retain(retain::Retention),
}

type Job<'a, T> = Box<dyn FnOnce() -> T + Send + 'a>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spread {
    Inline,
    Threads,
}

impl Spread {
    pub fn for_fold(fold: &Fold) -> Self {
        if fold.seen.len() < THREADS_FROM_EVENTS {
            Self::Inline
        } else {
            Self::Threads
        }
    }

    pub const fn for_snapshot(snapshot: &[u8]) -> Self {
        if snapshot.len() < THREADS_FROM_BYTES {
            Self::Inline
        } else {
            Self::Threads
        }
    }
}

fn all<T: Send>(spread: Spread, jobs: Vec<Job<'_, T>>) -> Vec<T> {
    #[cfg(not(target_arch = "wasm32"))]
    if spread == Spread::Threads {
        return std::thread::scope(|s| {
            let handles: Vec<_> = jobs.into_iter().map(|j| s.spawn(j)).collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                .collect()
        });
    }
    let _ = spread;
    jobs.into_iter().map(|j| j()).collect()
}

fn put_u64(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn take_bytes<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], Error> {
    let Some((head, tail)) = input.split_at_checked(len) else {
        return fail("snapshot ends mid-value");
    };
    *input = tail;
    Ok(head)
}

fn take_len(input: &mut &[u8]) -> Result<usize, Error> {
    let (mut value, mut shift) = (0u64, 0u32);
    loop {
        let byte = take_bytes(input, 1)?[0];
        let part = u64::from(byte & 0x7f);
        if shift > 63 || (shift == 63 && part > 1) {
            return fail("varint overflows 64 bits");
        }
        value |= part << shift;
        if byte & 0x80 == 0 {
            return usize::try_from(value).map_err(<Error as de::Error>::custom);
        }
        shift += 7;
    }
}

pub fn snapshot(fold: &Fold, spread: Spread) -> Result<Vec<u8>, Error> {
    let f = fold;
    let jobs: Vec<Job<'_, Result<Vec<u8>, Error>>> = vec![
        Box::new(move || {
            serde_json::to_vec(&(
                &f.next,
                &f.now_ms,
                Pairs(&f.children),
                Pairs(&f.dependents),
                &f.live,
                Pairs(&f.labelled),
                &f.marks,
            ))
        }),
        Box::new(move || serde_json::to_vec(&Pairs(&f.tasks))),
        Box::new(move || serde_json::to_vec(&Pairs(&f.seen))),
        Box::new(move || serde_json::to_vec(&f.entries)),
        Box::new(move || serde_json::to_vec(&f.access)),
        Box::new(move || serde_json::to_vec(&f.mirror)),
        Box::new(move || serde_json::to_vec(&f.said)),
        Box::new(move || serde_json::to_vec(&f.steers)),
        Box::new(move || serde_json::to_vec(&f.intents)),
        Box::new(move || serde_json::to_vec(&f.retention)),
    ];
    let bodies: Vec<_> = all(spread, jobs).into_iter().collect::<Result<_, _>>()?;
    let mut out = Vec::from(MAGIC.as_slice());
    put_u64(&mut out, SECTIONS.len() as u64);
    for (name, body) in SECTIONS.iter().zip(&bodies) {
        put_u64(&mut out, name.len() as u64);
        out.extend_from_slice(name.as_bytes());
        put_u64(&mut out, body.len() as u64);
    }
    out.reserve(bodies.iter().map(Vec::len).sum());
    for body in &bodies {
        out.extend_from_slice(body);
    }
    Ok(out)
}

pub fn restore(snapshot: &[u8], spread: Spread) -> Result<Fold, Error> {
    let Some(mut rest) = snapshot.strip_prefix(MAGIC.as_slice()) else {
        return fail("not a compact fold snapshot");
    };
    let count = take_len(&mut rest)?;
    if count != SECTIONS.len() && count != SECTIONS_BEFORE_RETAIN {
        return fail(format!(
            "snapshot has {count} sections, expected {}",
            SECTIONS.len()
        ));
    }
    let mut lengths = Vec::with_capacity(count);
    for expected in &SECTIONS[..count] {
        let size = take_len(&mut rest)?;
        let name = std::str::from_utf8(take_bytes(&mut rest, size)?).map_err(de::Error::custom)?;
        if name != *expected {
            return fail(format!("snapshot section {name}, expected {expected}"));
        }
        lengths.push(take_len(&mut rest)?);
    }
    let mut bodies: Vec<_> = lengths
        .into_iter()
        .map(|len| take_bytes(&mut rest, len))
        .collect::<Result<_, _>>()?;
    if !rest.is_empty() {
        return fail("snapshot has bytes after its last section");
    }
    if bodies.len() == SECTIONS_BEFORE_RETAIN {
        bodies.push(&[]);
    }
    let [
        head,
        tasks,
        seen,
        entries,
        access,
        mirror,
        said,
        steers,
        intents,
        retain,
    ] = <[&[u8]; 10]>::try_from(bodies).map_err(|_| de::Error::custom("snapshot sections"))?;
    let jobs: Vec<Job<'_, Result<Part, Error>>> = vec![
        Box::new(move || serde_json::from_slice(head).map(Part::Head)),
        Box::new(move || serde_json::from_slice(tasks).map(Part::Tasks)),
        Box::new(move || serde_json::from_slice(seen).map(Part::Seen)),
        Box::new(move || serde_json::from_slice(entries).map(Part::Entries)),
        Box::new(move || serde_json::from_slice(access).map(Part::Access)),
        Box::new(move || serde_json::from_slice(mirror).map(Part::Mirror)),
        Box::new(move || serde_json::from_slice(said).map(Part::Said)),
        Box::new(move || serde_json::from_slice(steers).map(Part::Steers)),
        Box::new(move || serde_json::from_slice(intents).map(Part::Intents)),
        Box::new(move || {
            if retain.is_empty() {
                Ok(Part::Retain(retain::Retention::new()))
            } else {
                serde_json::from_slice(retain).map(Part::Retain)
            }
        }),
    ];
    let parts: Vec<_> = all(spread, jobs)
        .into_iter()
        .zip(SECTIONS)
        .map(|(res, name)| {
            res.map_err(|e| de::Error::custom(format!("snapshot section {name}: {e}")))
        })
        .collect::<Result<_, _>>()?;
    let [
        Part::Head((next, now_ms, children, dependents, live, labelled, marks)),
        Part::Tasks(tasks),
        Part::Seen(seen),
        Part::Entries(entries),
        Part::Access(access),
        Part::Mirror(mirror),
        Part::Said(said),
        Part::Steers(steers),
        Part::Intents(intents),
        Part::Retain(retention),
    ] = <[Part; 10]>::try_from(parts)
        .ok()
        .ok_or_else(|| de::Error::custom("snapshot ended early"))?
    else {
        return fail("snapshot sections out of order");
    };
    Ok(Fold {
        next,
        now_ms,
        tasks: map(tasks),
        children: map(children),
        dependents: map(dependents),
        seen: map(seen),
        entries,
        access,
        mirror,
        live,
        posted: BTreeMap::new(),
        labelled: map(labelled),
        said,
        marks,
        steers,
        intents,
        retention,
        refused: None,
    })
}

pub fn restore_json(json: &[u8]) -> Result<Fold, Error> {
    let mut value: serde_json::Value = serde_json::from_slice(json)?;
    if mutated(Mutation::JsonSnapshotDropsEntries)
        && let Some(entries) = value.get_mut("entries")
    {
        *entries = serde_json::Value::Array(Vec::new());
    }
    serde_json::from_value(value)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::Spread;
    use crate::tasks::Terms;
    use crate::{Event, EventId, Fold, NewTask, Op, TaskId};

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    fn random_fold(rng: &mut Rng) -> Fold {
        let mut fold = Fold::new();
        let events = rng.below(300);
        let mut posted = 0u64;
        for seq in 1..=events {
            let task = TaskId(format!("t{}", rng.below(posted + 1)));
            let k = || format!("k{}", rng.below(4));
            let op = match rng.below(7) {
                0 if seq == 1 => Op::Charter {},
                0..=2 => {
                    posted += 1;
                    let parent = (posted > 1 && rng.below(2) == 0)
                        .then(|| TaskId(format!("t{}", 1 + rng.below(posted - 1))));
                    let labels = BTreeMap::from([(k(), format!("v{}", rng.below(9)))]);
                    let spec = format!("spec {}", rng.next());
                    Op::Post {
                        task: NewTask {
                            id: TaskId(format!("t{posted}")),
                            parent,
                            spec,
                            labels,
                            needs: Vec::new(),
                            terms: Terms::default(),
                        },
                    }
                }
                3 => Op::Claim {
                    task,
                    lease_ms: 1 + rng.below(10_000),
                    fence: None,
                    cap: None,
                },
                4 => Op::Reply {
                    task,
                    body: format!("reply {}", rng.next()),
                },
                5 => Op::Relabel {
                    task,
                    set: BTreeMap::from([(k(), "x".to_owned())]),
                    unset: BTreeSet::from([k()]),
                },
                _ => Op::Rank {
                    task,
                    rank: Some(rng.below(100)),
                },
            };
            let w = rng.below(3);
            let event = Event {
                id: EventId(format!("user:w{w}.{seq}")),
                by: format!("user:w{w}"),
                at_ms: seq * 10,
                op,
            };
            let _ = fold.apply(seq, &serde_json::to_string(&event).expect("encodes"));
        }
        fold
    }

    #[test]
    fn inline_and_threads_agree_on_random_folds() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..200 {
            let fold = random_fold(&mut rng);
            let inline = fold.snapshot_spread(Spread::Inline);
            assert_eq!(inline, fold.snapshot_spread(Spread::Threads));
            let restored = Fold::restore_spread(&inline, Spread::Inline).expect("restores");
            assert_eq!(restored, fold);
            assert_eq!(
                Fold::restore_spread(&inline, Spread::Threads).expect("restores"),
                restored
            );
            let mut mangled = inline.clone();
            if !mangled.is_empty() {
                let at = rng.below(mangled.len() as u64) as usize;
                mangled[at] ^= 1 << rng.below(8);
            }
            assert_eq!(
                Fold::restore_spread(&mangled, Spread::Inline).map_err(|e| e.to_string()),
                Fold::restore_spread(&mangled, Spread::Threads).map_err(|e| e.to_string()),
            );
        }
    }
}
