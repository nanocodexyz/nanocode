use std::{collections::BTreeMap, num::NonZeroUsize};

use serde::{Deserialize, Serialize};

use crate::sim::{Mutation, mutated};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Key {
    pub source: String,
    pub seq: u64,
    pub index: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub key: Key,
    pub target: String,
    pub part: u32,
    pub payload: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "delivery", rename_all = "snake_case")]
pub enum Row {
    Pending(Delivery),
    Delivered(Delivery),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    Exists,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ingest {
    First,
    Again,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outbox {
    #[serde(with = "rows")]
    rows: BTreeMap<Key, Row>,
}

impl Outbox {
    pub const fn new() -> Self {
        Self {
            rows: BTreeMap::new(),
        }
    }

    pub fn post(&mut self, delivery: Delivery) -> Result<(), Refusal> {
        if mutated(Mutation::DeliveryLost) && delivery.key.index > 0 {
            return Ok(());
        }
        match self.rows.get(&delivery.key) {
            None => {
                self.rows
                    .insert(delivery.key.clone(), Row::Pending(delivery));
                Ok(())
            }
            Some(Row::Pending(h) | Row::Delivered(h)) if *h == delivery => Ok(()),
            Some(_) => Err(Refusal::Exists),
        }
    }

    pub fn undelivered(&self, part: u32, max: NonZeroUsize) -> Vec<&Delivery> {
        self.rows
            .values()
            .filter_map(|r| match r {
                Row::Pending(d) if d.part == part => Some(d),
                _ => None,
            })
            .take(max.get())
            .collect()
    }

    pub fn next(&self) -> Option<&Delivery> {
        self.rows.values().find_map(|r| match r {
            Row::Pending(d) => Some(d),
            Row::Delivered(_) => None,
        })
    }

    pub fn pending_of<'a>(
        &'a self,
        source: &'a str,
        seq: u64,
    ) -> impl Iterator<Item = &'a Key> + 'a {
        self.rows.iter().filter_map(move |(k, r)| {
            (matches!(r, Row::Pending(_)) && k.source == source && k.seq == seq).then_some(k)
        })
    }

    pub fn ingest(&mut self, key: &Key) -> Result<Ingest, Refusal> {
        let row = self.rows.get_mut(key).ok_or(Refusal::Unknown)?;
        match row {
            Row::Pending(d) => {
                *row = Row::Delivered(d.clone());
                Ok(Ingest::First)
            }
            Row::Delivered(_) if mutated(Mutation::DeliveryIngestedTwice) => Ok(Ingest::First),
            Row::Delivered(_) => Ok(Ingest::Again),
        }
    }

    pub fn pending(&self) -> usize {
        self.rows
            .values()
            .filter(|r| matches!(r, Row::Pending(_)))
            .count()
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

mod rows {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serializer};

    use super::{Key, Row};

    pub fn serialize<S: Serializer>(rows: &BTreeMap<Key, Row>, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(rows.values())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<Key, Row>, D::Error> {
        Ok(Vec::<Row>::deserialize(d)?
            .into_iter()
            .map(|r| {
                let (Row::Pending(d) | Row::Delivered(d)) = &r;
                (d.key.clone(), r)
            })
            .collect())
    }
}
