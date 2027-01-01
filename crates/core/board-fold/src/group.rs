use nanocode_durability_core::StoreError;

use crate::{
    Applied, BoardError, Event, Fold, applied,
    sim::{Mutation, mutated},
    unsettled,
};

struct Member {
    event: Event,
    body: String,
    verdict: Option<Result<Applied, BoardError>>,
}

struct Landing {
    first: u64,
    members: Vec<usize>,
    error: StoreError,
}

pub struct Group {
    members: Vec<Member>,
    planned: Vec<usize>,
    landing: Option<Landing>,
    rounds: u64,
    fresh: bool,
}

pub enum GroupStep {
    Done,
    Append {
        first: u64,
        rows: Vec<(u64, String)>,
    },
    Scan {
        from: u64,
    },
}

impl Fold {
    pub fn group(&self, events: Vec<Event>) -> Group {
        let members = events
            .into_iter()
            .map(|event| match serde_json::to_string(&event) {
                Ok(body) => Member {
                    event,
                    body,
                    verdict: None,
                },
                Err(error) => Member {
                    event,
                    body: String::new(),
                    verdict: Some(Err(BoardError::Corrupt {
                        seq: self.next,
                        detail: error.to_string(),
                    })),
                },
            })
            .collect();
        Group {
            members,
            planned: Vec::new(),
            landing: None,
            rounds: 0,
            fresh: false,
        }
    }
}

impl Group {
    pub fn bound(&mut self, scope: &str, max: Option<u64>) {
        for m in self.members.iter_mut().filter(|m| m.verdict.is_none()) {
            if let Err(error) = crate::row_fits(scope, &m.body, max) {
                m.verdict = Some(Err(error));
            }
        }
        assert!(self.planned.is_empty());
    }

    pub const fn len(&self) -> usize {
        self.members.len()
    }
    pub const fn is_empty(&self) -> bool {
        self.members.is_empty()
    }
    pub const fn rounds(&self) -> u64 {
        self.rounds
    }

    fn settle_known(&mut self, fold: &Fold) {
        for m in self.members.iter_mut().filter(|m| m.verdict.is_none()) {
            if let Some(verdict) = fold.outcome(&m.event.id) {
                m.verdict = Some(applied(&m.event.id, verdict));
            }
        }
    }

    pub fn plan(&mut self, fold: &Fold) -> GroupStep {
        self.settle_known(fold);
        let (mut planned, mut waiting) = (Vec::new(), Vec::new());
        for (i, m) in self.members.iter().enumerate() {
            if m.verdict.is_some() {
                continue;
            }
            match fold.judge(&m.event) {
                Ok(()) => planned.push(i),
                Err(r) => waiting.push((i, r)),
            }
        }
        if planned.is_empty() {
            if !self.fresh && !waiting.is_empty() {
                return GroupStep::Scan { from: fold.next };
            }
            for (i, r) in waiting {
                self.members[i].verdict = Some(Err(BoardError::Rejected(r)));
            }
            self.planned.clear();
            return GroupStep::Done;
        }
        let first = fold.next;
        let step = 1 + u64::from(mutated(Mutation::GroupSkipsSeq));
        let rows = planned
            .iter()
            .enumerate()
            .map(|(off, &i)| (first + off as u64 * step, self.members[i].body.clone()))
            .collect();
        self.planned = planned;
        self.rounds += 1;
        GroupStep::Append { first, rows }
    }

    pub fn acknowledged(&mut self, fold: &mut Fold, first: u64) -> Result<(), BoardError> {
        let planned = std::mem::take(&mut self.planned);
        self.fresh = true;
        for (off, &i) in planned.iter().enumerate() {
            fold.apply_event(first + off as u64, &self.members[i].event)?;
        }
        for (off, &i) in planned.iter().enumerate() {
            let m = &mut self.members[i];
            if mutated(Mutation::GroupVerdictFromPlan) {
                m.verdict = Some(Ok(Applied {
                    seq: first + off as u64,
                    event: m.event.id.clone(),
                }));
                continue;
            }
            let Some(verdict) = fold.outcome(&m.event.id) else {
                return Err(BoardError::Corrupt {
                    seq: first + off as u64,
                    detail: format!("the store acknowledged {} but it did not fold", m.event.id),
                });
            };
            m.verdict = Some(applied(&m.event.id, verdict));
        }
        Ok(())
    }

    pub fn failed(&mut self, first: u64, error: StoreError) {
        let members = std::mem::take(&mut self.planned);
        self.landing = Some(Landing {
            first,
            members,
            error,
        });
    }

    pub fn read(
        &mut self,
        fold: &mut Fold,
        rows: Result<Vec<(u64, String)>, StoreError>,
    ) -> Result<(), BoardError> {
        let landing = self.landing.take();
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                let landed: &[usize] = landing.as_ref().map_or(&[], |l| &l.members);
                let fenced = landing
                    .as_ref()
                    .is_some_and(|l| matches!(l.error, StoreError::Fenced));
                for (i, m) in self.members.iter_mut().enumerate() {
                    if m.verdict.is_some() {
                        continue;
                    }
                    m.verdict = Some(Err(if landed.contains(&i) {
                        if fenced {
                            unsettled(&m.event.id, StoreError::Fenced)
                        } else {
                            BoardError::Unsettled {
                                event: m.event.id.clone(),
                                error: error.clone(),
                            }
                        }
                    } else {
                        BoardError::Store(error.clone())
                    }));
                }
                return Ok(());
            }
        };
        for (seq, body) in rows {
            fold.apply(seq, &body)?;
        }
        self.fresh = true;
        self.settle_known(fold);
        let Some(landing) = landing else {
            return Ok(());
        };
        let open: Vec<usize> = landing
            .members
            .iter()
            .copied()
            .filter(|&i| self.members[i].verdict.is_none())
            .collect();
        if open.is_empty() {
            return Ok(());
        }
        if open.len() < landing.members.len() {
            return Err(BoardError::Corrupt {
                seq: landing.first,
                detail: format!(
                    "the store landed {} of a group of {}",
                    landing.members.len() - open.len(),
                    landing.members.len()
                ),
            });
        }
        if fold.next <= landing.first {
            for i in open {
                let m = &mut self.members[i];
                m.verdict = Some(Err(unsettled(&m.event.id, landing.error.clone())));
            }
        }
        Ok(())
    }

    pub fn settled(self) -> Vec<Result<Applied, BoardError>> {
        self.members
            .into_iter()
            .map(|m| {
                m.verdict.unwrap_or_else(|| {
                    Err(BoardError::Dropped(
                        "the group ended before this write settled".into(),
                    ))
                })
            })
            .collect()
    }

    pub fn fail_open(&mut self, error: &BoardError) {
        self.planned.clear();
        self.landing = None;
        for m in self.members.iter_mut().filter(|m| m.verdict.is_none()) {
            m.verdict = Some(Err(error.clone()));
        }
    }
}
