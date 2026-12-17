//! The resource owner never execs. Policy changes only at explicit safe points
//! on the owning thread. Background sync, store and PTY code keep their state.
pub(crate) mod policy;
mod registry;
mod worker;
use crate::{Result, Safe};
use policy::Decision;
pub use registry::command;
use registry::{Prepared, Registration, Request};
use std::{
    cell::RefCell,
    path::PathBuf,
    thread::JoinHandle,
    time::{Duration, Instant},
};
use worker::Worker;

const REV: &str = env!("ASWAP_BUILD_REV");

pub fn serve() -> Result<()> {
    worker::serve().safe("policy channel closed")
}

// Selection is called deep inside the recovery/commit paths and on other
// threads. Only the run/watch thread participates in an update.
thread_local! {
    static ACTIVE: RefCell<Option<Worker>> = const { RefCell::new(None) };
}

fn remote(request: &Decision, accepts: impl FnOnce(u64) -> bool) -> Option<u64> {
    ACTIVE.with_borrow_mut(|slot| {
        let result = slot.as_mut()?.ask(request).filter(|v| accepts(*v));
        if result.is_none() {
            *slot = None;
        }
        result
    })
}

struct Owner {
    pin: PathBuf,
    registration: Registration,
    next: Instant,
    preparing: Option<(Request, JoinHandle<Result<Prepared>>)>,
    active: bool,
}

pub struct Host(Option<Owner>);
impl Host {
    pub fn new(role: &'static str) -> Result<Self> {
        if std::env::var_os("ASWAP_UPDATE_BIN").is_none() {
            return Ok(Self(None));
        }
        let pin = registry::pin()?;
        let registration = Registration::new(&pin, role)?;
        Ok(Self(Some(Owner {
            pin,
            registration,
            next: Instant::now(),
            preparing: None,
            active: false,
        })))
    }

    pub fn checkpoint(&mut self) {
        let Some(owner) = &mut self.0 else { return };
        if Instant::now() < owner.next {
            return;
        }
        owner.next = Instant::now() + Duration::from_millis(500);
        ACTIVE.with_borrow_mut(|slot| {
            if owner.active
                && slot
                    .as_mut()
                    .is_none_or(|w| !matches!(w.child.try_wait(), Ok(None)))
            {
                *slot = None;
                owner.active = false;
                owner.registration.report(None, None, false);
            }
            if let Some((_, job)) = &owner.preparing {
                if !job.is_finished() {
                    return;
                }
                let (req, job) = owner.preparing.take().unwrap();
                let candidate = job.join().ok().and_then(Result::ok);
                if let Some(mut ready) = candidate
                    && matches!(ready.worker.child.try_wait(), Ok(None))
                    && ready
                        .worker
                        .ask(&Decision::Sync)
                        .is_some_and(|v| (1..=30).contains(&v))
                    && ready.matches(&owner.pin)
                    && owner.registration.request().as_ref() == Some(&req)
                    && owner
                        .registration
                        .report(Some(&req), Some(&ready.worker), true)
                {
                    *slot = Some(ready.worker);
                    owner.active = true;
                } else {
                    owner.registration.report(Some(&req), slot.as_ref(), false);
                }
            }
            if let Some(req) = owner.registration.request() {
                let pin = owner.pin.clone();
                let copy = req.clone();
                match std::thread::Builder::new().spawn(move || copy.prepare(&pin)) {
                    Ok(job) => owner.preparing = Some((req, job)),
                    Err(_) => {
                        owner.registration.report(Some(&req), slot.as_ref(), false);
                    }
                }
            }
        });
    }

    pub fn sleep(&mut self, duration: Duration) {
        if self.0.is_none() {
            return std::thread::sleep(duration);
        }
        let start = Instant::now();
        while start.elapsed() < duration {
            self.checkpoint();
            std::thread::sleep(
                duration
                    .saturating_sub(start.elapsed())
                    .min(Duration::from_millis(500)),
            );
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.0.is_some() {
            ACTIVE.with_borrow_mut(|slot| *slot = None);
        }
    }
}
