use std::{sync::Arc, time::Duration};

use nanocode_platform::Instant;
use nanocode_sync::{Atom, Notify};

#[derive(Default)]
pub(crate) struct Admission {
    released: Notify,
    state: Atom<State>,
}

#[derive(Clone, Copy, Default)]
struct State {
    epoch: u64,
    in_flight: usize,
    resume: Option<Instant>,
    window: Option<f64>,
}

enum Closed {
    Cooling(Instant),
    Full,
}

pub(crate) struct Permit {
    admission: Arc<Admission>,
    epoch: u64,
}

impl Admission {
    fn try_enter(self: &Arc<Self>, now: Instant) -> Result<Permit, Closed> {
        self.state
            .modify(|s| {
                if let Some(resume) = s.resume.filter(|r| *r > now) {
                    return Err(Closed::Cooling(resume));
                }
                if s.window.is_some_and(|w| s.in_flight as f64 >= w) {
                    return Err(Closed::Full);
                }
                s.in_flight += 1;
                Ok(s.epoch)
            })
            .map(|epoch| Permit {
                admission: Arc::clone(self),
                epoch,
            })
    }

    pub(crate) async fn admit(self: &Arc<Self>) -> Permit {
        loop {
            let now = nanocode_platform::now();
            let cooling = {
                let mut released = std::pin::pin!(self.released.notified());
                released.as_mut().enable();
                match self.try_enter(now) {
                    Ok(permit) => return permit,
                    Err(Closed::Cooling(resume)) => Some(resume),
                    Err(Closed::Full) => {
                        released.await;
                        None
                    }
                }
            };
            if let Some(resume) = cooling {
                nanocode_platform::sleep(resume.saturating_duration_since(now)).await;
            }
        }
    }

    pub(crate) fn try_admit(self: &Arc<Self>) -> Option<Permit> {
        self.try_enter(nanocode_platform::now()).ok()
    }
}

impl Permit {
    pub(crate) fn accepted(self) {
        let opened = self.admission.state.update(|s| match s.window {
            Some(w) if s.in_flight as f64 >= w.floor() => {
                let grown = w + 1.0 / w;
                s.window = Some(grown);
                grown.floor() > w.floor()
            }
            _ => false,
        });
        if opened {
            self.admission.released.notify_one();
        }
    }

    pub(crate) fn throttled(self, retry_after: Option<Duration>) {
        let now = nanocode_platform::now();
        self.admission.state.update(|s| {
            if s.epoch == self.epoch {
                s.epoch += 1;
                s.window = Some((s.in_flight as f64 / 2.0).max(1.0));
            }
            if let Some(resume) = retry_after.and_then(|d| now.checked_add(d)) {
                s.resume = Some(s.resume.map_or(resume, |cur| cur.max(resume)));
            }
        });
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.admission.state.update(|s| s.in_flight -= 1);
        self.admission.released.notify_one();
    }
}
