//! The step driver: a kind's manifest played on any [`Harness`] (spec §4,
//! §6). Starting answers dialogs until the TUI is ready or asks for a
//! login; a read types the manifest's steps, waits for their patterns,
//! snapshots the screen and dismisses it.
//!
//! Outcomes map onto aswapd's harness states (spec §6): `Ok` is Ready,
//! [`DriveErr::LoginRequired`] is NeedsLogin, [`DriveErr::Wedged`] is
//! Wedged (timeout, unknown modal, exit). Backoff and recycling are the
//! pool's (P9a).
use crate::{Exit, Harness, PtyError, WaitErr, clock};
use aswap_core::{
    Key, Screen,
    manifest::{self, Pattern, Step},
};
use std::time::Duration;

/// At most this many dialog answers while starting: more is a loop.
pub const MAX_DIALOGS: usize = 16;

/// Why a TUI is wedged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wedge {
    /// Not ready (nor a login, nor a dialog) within `ready.timeout_s`:
    /// slow, hung, or an unknown modal.
    ReadyTimeout,
    /// A dialog stayed on screen after its keys were sent.
    DialogStuck,
    /// More than [`MAX_DIALOGS`] dialogs.
    DialogLoop,
    /// Step `index`'s pattern did not appear within its timeout.
    StepTimeout { index: usize },
    /// The TUI exited.
    Exited(Exit),
}
impl Wedge {
    pub fn code(self) -> &'static str {
        match self {
            Self::ReadyTimeout => "ready-timeout",
            Self::DialogStuck => "dialog-stuck",
            Self::DialogLoop => "dialog-loop",
            Self::StepTimeout { .. } => "step-timeout",
            Self::Exited(_) => "exited",
        }
    }
}

/// Why driving a TUI stopped. Each carries the last screen (redacted
/// `Debug`) for the kind's parser; never log it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriveErr {
    /// A `login_required` pattern is on screen.
    LoginRequired(Screen),
    Wedged(Screen, Wedge),
    /// Input or output failed.
    Failed(Screen, PtyError),
}
impl DriveErr {
    pub fn code(&self) -> &'static str {
        match self {
            Self::LoginRequired(_) => "login-required",
            Self::Wedged(_, w) => w.code(),
            Self::Failed(_, e) => e.code(),
        }
    }
    pub fn screen(&self) -> &Screen {
        match self {
            Self::LoginRequired(s) | Self::Wedged(s, _) | Self::Failed(s, _) => s,
        }
    }
}

/// Whether any of `patterns` matches the screen.
pub fn any(screen: &Screen, patterns: &[Pattern]) -> bool {
    patterns.iter().any(|p| screen.matches(p.regex()))
}

fn failed(h: &dyn Harness, e: PtyError) -> DriveErr {
    DriveErr::Failed(h.screen(), e)
}

/// Waits for the TUI to be ready, answering its dialogs: `Ok` with the
/// ready screen. A login screen wins over everything, a dialog over the
/// ready pattern (a dialog's menu may look like a prompt).
pub fn start(h: &mut dyn Harness, cfg: &manifest::Harness) -> Result<Screen, DriveErr> {
    let deadline = clock::after(Duration::from_secs(cfg.ready.timeout_s));
    let login = &cfg.login_required;
    let mut answered = 0;
    loop {
        let screen = h
            .wait(
                &|s| {
                    any(s, login)
                        || any(s, &cfg.ready.any)
                        || cfg.dialogs.iter().any(|d| s.matches(d.matches.regex()))
                },
                deadline,
            )
            .map_err(|e| wait_err(e, Wedge::ReadyTimeout))?;
        if any(&screen, login) {
            return Err(DriveErr::LoginRequired(screen));
        }
        let Some(dialog) = cfg
            .dialogs
            .iter()
            .find(|d| screen.matches(d.matches.regex()))
        else {
            return Ok(screen);
        };
        if answered == MAX_DIALOGS {
            return Err(DriveErr::Wedged(screen, Wedge::DialogLoop));
        }
        answered += 1;
        h.send(&dialog.keys).map_err(|e| failed(h, e))?;
        // The dialog must go away before the screen is judged again.
        let pattern = dialog.matches.regex();
        let gone = h
            .wait(&|s| !s.matches(pattern) || any(s, login), deadline)
            .map_err(|e| wait_err(e, Wedge::DialogStuck))?;
        if any(&gone, login) {
            return Err(DriveErr::LoginRequired(gone));
        }
    }
}

fn wait_err(e: WaitErr, timeout: Wedge) -> DriveErr {
    match e {
        WaitErr::Timeout(s) => DriveErr::Wedged(s, timeout),
        WaitErr::Exited(s, exit) => DriveErr::Wedged(s, Wedge::Exited(exit)),
        WaitErr::Failed(s, e) => DriveErr::Failed(s, e),
    }
}

/// Plays `steps`; a login screen during a wait ends them. Returns the
/// screen after the last step.
pub fn run_steps(
    h: &mut dyn Harness,
    steps: &[Step],
    login_required: &[Pattern],
) -> Result<Screen, DriveErr> {
    for (index, step) in steps.iter().enumerate() {
        match step {
            Step::Type(text) => h.type_text(text).map_err(|e| failed(h, e))?,
            Step::Key(key) => h.send(&[*key]).map_err(|e| failed(h, e))?,
            Step::Wait { until, timeout_s } => {
                let deadline = clock::after(Duration::from_secs(*timeout_s));
                let pattern = until.regex();
                let screen = h
                    .wait(&|s| s.matches(pattern) || any(s, login_required), deadline)
                    .map_err(|e| wait_err(e, Wedge::StepTimeout { index }))?;
                if !screen.matches(pattern) {
                    return Err(DriveErr::LoginRequired(screen));
                }
            }
        }
    }
    Ok(h.screen())
}

/// Sends the dismiss keys (best effort: the screen was already read).
pub fn dismiss(h: &mut dyn Harness, keys: &[Key]) -> Result<(), PtyError> {
    if keys.is_empty() {
        return Ok(());
    }
    h.send(keys)
}

/// One scripted read: `steps`, the screen snapshot, then `dismiss` (sent
/// after a failed step too, to leave the TUI where it was).
pub fn read(
    h: &mut dyn Harness,
    steps: &[Step],
    dismiss_keys: &[Key],
    login_required: &[Pattern],
) -> Result<Screen, DriveErr> {
    let snapshot = run_steps(h, steps, login_required);
    let dismissed = dismiss(h, dismiss_keys);
    let screen = snapshot?;
    dismissed.map_err(|e| DriveErr::Failed(screen.clone(), e))?;
    Ok(screen)
}

/// A usage read from the manifest (`[usage]`).
pub fn read_usage(h: &mut dyn Harness, m: &manifest::Manifest) -> Result<Screen, DriveErr> {
    read(
        h,
        &m.usage.steps,
        &m.usage.dismiss,
        &m.harness.login_required,
    )
}

/// A manifest action (`[actions.*]`).
pub fn run_action(
    h: &mut dyn Harness,
    action: &manifest::Action,
    login_required: &[Pattern],
) -> Result<Screen, DriveErr> {
    read(h, &action.steps, &action.dismiss, login_required)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HarnessState, Liveness, Result};
    use aswap_core::MonoTime;

    /// A dialog that comes back every time it is answered.
    #[derive(Default)]
    struct Nagging {
        hidden: bool,
        sent: Vec<String>,
    }
    impl Harness for Nagging {
        fn screen(&self) -> Screen {
            let text = if self.hidden {
                ""
            } else {
                "Trust this folder?"
            };
            Screen::new(40, 2, [text])
        }
        fn send(&mut self, keys: &[Key]) -> Result<()> {
            self.sent.extend(keys.iter().map(Key::to_string));
            self.hidden = true;
            Ok(())
        }
        fn type_text(&mut self, text: &str) -> Result<()> {
            self.sent.push(text.to_owned());
            Ok(())
        }
        fn wait(
            &mut self,
            until: &dyn Fn(&Screen) -> bool,
            _: MonoTime,
        ) -> Result<Screen, WaitErr> {
            if !until(&self.screen()) {
                self.hidden = !self.hidden;
            }
            let screen = self.screen();
            if until(&screen) {
                Ok(screen)
            } else {
                Err(WaitErr::Timeout(screen))
            }
        }
        fn liveness(&mut self) -> Liveness {
            Liveness::Running
        }
        fn stop(self: Box<Self>, _: Duration) {}
        fn freeze(&mut self) -> Result<HarnessState> {
            Err(PtyError::Unsupported)
        }
    }

    fn harness_cfg() -> manifest::Harness {
        let m = aswap_core::Manifest::parse(include_str!("../tests/data/fake.toml")).unwrap();
        m.harness
    }

    #[test]
    fn a_dialog_that_keeps_coming_back_is_a_loop() {
        let mut h = Nagging::default();
        let err = start(&mut h, &harness_cfg()).unwrap_err();
        assert_eq!(err.code(), "dialog-loop");
        assert_eq!(h.sent.len(), MAX_DIALOGS);
    }

    #[test]
    fn steps_run_in_order_and_a_timeout_names_its_step() {
        let mut h = Nagging {
            hidden: true,
            ..Nagging::default()
        };
        let steps = [
            Step::Type("/x".into()),
            Step::Key(Key::Enter),
            Step::Wait {
                until: Pattern::new("never").unwrap(),
                timeout_s: 1,
            },
        ];
        let err = read(&mut h, &steps, &[Key::Escape], &[]).unwrap_err();
        assert_eq!(
            err,
            DriveErr::Wedged(err.screen().clone(), Wedge::StepTimeout { index: 2 })
        );
        // Dismissed even though the read failed.
        assert_eq!(h.sent, ["/x", "Enter", "Escape"]);
    }
}
