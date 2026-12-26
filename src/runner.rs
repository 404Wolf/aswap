#[cfg(not(test))]
use crate::now;
#[cfg(test)]
use wake_process_tests::now;

use crate::terminal::Terminal;
use crate::{
    Result, Safe,
    provider::Provider,
    store::{self, Account, Store},
    switch_gate::SwitchGate,
    usage,
};
use std::{
    collections::hash_map::RandomState,
    fs::File,
    hash::BuildHasher,
    io::{IsTerminal, Read, Seek, SeekFrom, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Stdio},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

fn stop(child: &mut Child) -> Result<std::process::ExitStatus> {
    // SAFETY: the pid belongs to our unreaped child; no other process can reuse it.
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGTERM);
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().safe("cannot wait for provider")? {
            return Ok(status);
        }
        if std::time::Instant::now() >= deadline {
            child.kill().safe("cannot stop provider")?;
            return child.wait().safe("cannot reap provider");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
/// A running provider: (child, auto, pass-through).
struct Running(Child, bool, bool);
impl Drop for Running {
    fn drop(&mut self) {
        let pid = self.0.id() as libc::pid_t;
        if self.1 && matches!(self.0.try_wait(), Ok(None)) {
            // SAFETY: this unreaped auto child leads its own process group.
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
            // Pass-through in its own group (piped stdin): see spawn_pass.
            if self.2 && unsafe { libc::getpgid(pid) } == pid {
                // Pass-through: give the group a moment to end on TERM, then
                // kill what is left of it while the leader is still unreaped
                // (so its group id can't have been reused).
                let deadline = Instant::now() + PASS_STOP_GRACE;
                while !exited_unreaped(pid) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                // SAFETY: as above; the leader is not reaped yet.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// How long a stopped pass-through provider gets to end on TERM.
const PASS_STOP_GRACE: Duration = Duration::from_secs(2);
/// Whether our child `pid` has exited, without reaping it.
fn exited_unreaped(pid: libc::pid_t) -> bool {
    // SAFETY: waitid writes the zeroed siginfo; WNOWAIT leaves the child
    // to be reaped by its owner.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) == 0
            && info.si_pid() != 0
    }
}

/// Every run has its own live lease and access-only authentication view.
/// Auto sessions keep a stable history directory while changing credentials.
pub fn run(
    store: &Store,
    provider: Provider,
    name: Option<&str>,
    args: &[String],
    auto: bool,
) -> Result<i32> {
    let checked_args = (provider == Provider::Agy)
        .then(|| crate::agy::check_args(args))
        .transpose()?;
    let args = checked_args.as_ref().map_or(args, |checked| &checked.args);
    if provider == Provider::Agy
        && let Some(id) = crate::agy::conversation_arg(args)
    {
        // A conversation an older aswap kept in its private home resumes
        // from the shared one.
        if let Some(legacy) = store.agy_legacy_home()
            && crate::agy::import_conversation(&legacy, &store.provider_home(provider)?, id)?
        {
            eprintln!(
                "aswap: copied agy conversation {id} from {} into {}",
                legacy.display(),
                store.provider_home(provider)?.display()
            );
        }
    }
    let pinned = name;
    // Nothing runs yet: wait out a full disk or a busy store rather than exit.
    store::set_patience(PREPARE_PATIENCE);
    let mut auto_args = if auto {
        Some(crate::session::AutoArgs::parse(provider, args)?)
    } else {
        None
    };
    // A follower whose owner is unreachable, slow or disagrees still launches
    // on its last synced profiles; the in-session poll keeps retrying. Only a
    // follower with no usable profile yet waits for the owner.
    let synced = {
        let _lock = store.lock()?;
        launch_seed(store, &store.load()?, provider, pinned, auto).is_ok()
    };
    if synced {
        drop(background_poll(store));
    } else if let Err(err) = crate::coordination::poll(store, None, false) {
        eprintln!("aswap: {err}; launching with the last synced profiles");
    }
    // Followers: keep the owner's push stream open unless another run or the
    // monitor already does, so a rotated token arrives within about a second.
    crate::coordination::spawn_sync(store);
    let mut account = {
        let _lock = store.lock()?;
        launch_seed(store, &store.load()?, provider, pinned, auto)?
    };
    let mut models = if auto {
        crate::models::Gate::new(provider, args)?
    } else {
        crate::models::Gate::default()
    };
    if auto && provider != Provider::Agy {
        models.resolve(store, &account)?;
        let (mut entries, settings) = patiently("reading usage", || observations(store, provider))?;
        entries.retain(|(a, _)| settings.allows(&a.label, pinned));
        let _ = models.filter(store, &account.label, entries);
    }
    let mut lease = patiently("reserving the account", || {
        let mut account = account.clone();
        let mut fallback = None;
        let _lock = store.lock()?;
        let state = store.load()?;
        if auto {
            let settings = state.auto.get(&provider).cloned().unwrap_or_default();
            // agy: judged by the session model's family (Gate), and only
            // when no account was named, so an explicit --account is kept.
            if provider != Provider::Agy || pinned.is_none() {
                let entries = models.filter_cached(
                    store,
                    &account.label,
                    entries_from_cache(store, provider)?,
                );
                trace_candidates("launch", &entries, settings.threshold, now(), None);
                let current = state
                    .active
                    .get(&provider)
                    .filter(|label| pinned.is_none() && !settings.allows(label, None))
                    .map_or(account.label.as_str(), String::as_str);
                let at = now();
                let best = launch_choice(
                    provider,
                    current,
                    &entries,
                    &settings,
                    at,
                    pinned,
                    models.agy_family(),
                );
                if let Some(best) = best {
                    account = best.clone();
                    fallback = quota_fallback(&account, &entries, &settings, at, pinned);
                }
            }
            if !settings.allows(&account.label, pinned) {
                return Err(crate::Error(
                    "no unreserved account available for automatic launch",
                ));
            }
        }
        store.account(&state, provider, Some(&account.label))?;
        Ok((
            account.clone(),
            Arc::new(store.lease_locked(&account)?),
            fallback,
        ))
    })
    .map(|(chosen, lease, fallback)| {
        report_quota_fallback(&chosen, fallback);
        account = chosen;
        lease
    })?;
    let _ = crate::refresh::for_run(store, &account);
    let history_owner = account.label.clone();
    // Retain the history owner's lease even after switching credentials.
    let history_lease = auto.then(|| Arc::clone(&lease));
    {
        let _lock = store.lock()?;
        store.account(&store.load()?, provider, Some(&account.label))?;
    }
    let mut view = patiently("preparing the provider's view", || {
        crate::shared::View::prepare(store, &account)
    })?;
    patiently("recording the session's view", || lease.view(&view.path))?;
    if provider == Provider::Agy
        && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
    {
        // Once per run: agy and the tools it runs see no session bus, so
        // agy keeps this account's login in the view's own file.
        eprintln!(
            "aswap: agy runs without the D-Bus session bus (per-account login file); Secret Service is unavailable to tools inside it"
        );
    }
    if auto_args.as_ref().is_some_and(|a| a.ambiguous) {
        let help =
            crate::session::option_help(provider, store.command(provider, &view.path)?, args);
        auto_args = Some(crate::session::AutoArgs::parse_with_help(
            provider, args, &help,
        )?);
    }
    // A one-shot agy call from a script (its input or output isn't a
    // terminal) runs without a PTY: a PTY would echo piped input, turn
    // "\n" into "\r\n", merge stderr into stdout and let agy's own
    // terminal queries through. Interactive sessions keep the PTY.
    let pass = auto
        && provider == Provider::Agy
        && auto_args.as_ref().is_some_and(|a| a.one_shot)
        && !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal());
    let mut terminal = if auto {
        let mut terminal = if pass {
            Terminal::passthrough()?
        } else {
            Terminal::open()?
        };
        terminal.codex = provider == Provider::Codex;
        terminal.agy = provider == Provider::Agy;
        Some(terminal)
    } else {
        None
    };
    let mut launch_args = auto_args
        .as_ref()
        .map_or_else(|| args.to_vec(), |a| a.initial.clone());
    if models.pin
        && let Some(model) = &models.required
    {
        // Freeze the effective model across account switches and config edits.
        let index = launch_args
            .iter()
            .position(|a| a == "--")
            .unwrap_or(launch_args.len());
        launch_args.splice(index..index, ["--model".into(), model.clone()]);
        let sticky = &mut auto_args.as_mut().expect("auto model arguments").sticky;
        sticky.extend(["--model".into(), model.clone()]);
    }
    // Pass-through: a limit hit before any answer runs this same call again.
    let first_args = launch_args.clone();
    let mut tracker = if let Some(args) = &auto_args {
        Some(crate::session::Tracker::new(
            provider,
            &view.home,
            args.id.clone(),
        )?)
    } else {
        None
    };
    let mut rejected = Rejected::default();
    let mut switches = 0;
    let mut gate = SwitchGate::open(store);
    let mut restarts = Restarts::default();
    let mut next_sync = 0;
    let mut syncing: Option<std::thread::JoinHandle<bool>> = None;
    let mut auth_restarts = 0;
    let mut next_agy_prompt: Option<(String, String)> = None;
    let herdr_terminal = (auto && !pass)
        .then(|| {
            std::env::var("HC_TERMINAL_ID")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .flatten();
    let mut herdr_synced: Option<String> = None;
    let wake_seed = RandomState::new().hash_one(std::process::id());
    // A follower learns of a rotation from the owner, a moment after the old
    // token stopped working: give it this long to arrive before deciding
    // that a login error means the account itself has expired.
    let follower = crate::coordination::follower(store).unwrap_or(false);
    let settle = if follower {
        AUTH_SETTLE
    } else {
        Duration::ZERO
    };
    loop {
        // What this provider starts with, to tell a token that rotated under
        // it from one that has really expired.
        let launched = access_print(provider, &view.path.join(provider.auth_file()));
        eprintln!(
            "aswap: using {provider}:{} (supervisor PID {})",
            account.label,
            std::process::id()
        );
        // A restarted or `--resume`/`--continue` provider redraws the
        // conversation it resumes, including any historical login error from
        // scrollback. Enable the resume guard both when the exact transcript is
        // already known and when an ID-less `--continue` / picker `--resume`
        // launches in a Claude home that already contains persisted transcripts
        // (so early redraws before Tracker discovers the session ID cannot
        // falsely latch auth).
        let resumed = switches > 0
            || (auto_args.as_ref().is_some_and(|a| a.resuming)
                && (tracker
                    .as_ref()
                    .and_then(crate::session::Tracker::transcript)
                    .is_some()
                    || (provider == Provider::Claude && claude_has_existing_transcripts(store))));
        let mut pending_agy_prompt = next_agy_prompt
            .take()
            .map(|(id, prompt)| PendingAgyPrompt::new(id, prompt));
        let mut agy_prompt_sent = false;
        let initial_prompt = switches == 0 && auto_args.as_ref().is_some_and(|a| a.initial_prompt);
        let mut quiet = Quiet::new(tracker.as_ref());
        let mut limits = crate::limits::Limits::new(tracker.as_ref()).with_owner_quota(follower);
        let mut cmd = store.command(provider, &view.path)?;
        cmd.args(&launch_args);
        let supervisor = std::process::id();
        // SAFETY: only async-signal-safe syscalls run after fork. Close the
        // spawn/record gap: a killed supervisor cannot leave an untracked provider.
        // Without Linux's parent-death signal (macOS), a provider whose
        // supervisor is SIGKILLed keeps running on its own; a supervisor that
        // exits normally still stops it.
        unsafe {
            cmd.pre_exec(move || {
                #[cfg(target_os = "linux")]
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != supervisor {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let mut child = Running(
            if let Some(terminal) = &mut terminal {
                terminal.spawn(&mut cmd)?
            } else {
                cmd.stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .safe("cannot launch provider executable")?
            },
            auto,
            pass,
        );
        if let Some(terminal) = &mut terminal {
            terminal.quiet_auth = resumed;
        }
        // From here on the provider runs: store trouble costs at most a short
        // wait per tick, and its bookkeeping is retried on later ticks; it
        // never ends the provider.
        store::set_patience(SUPERVISE_PATIENCE);
        let mut hiccups = Hiccups::default();
        hiccups.note("recording the session lease", lease.child(child.0.id()));
        if let Some(history) = &history_lease
            && !Arc::ptr_eq(history, &lease)
        {
            hiccups.note(
                "recording the history lease",
                history.history_child(child.0.id()),
            );
        }
        let mut limited = false;
        let mut agy_third_party = false;
        let mut expired = false;
        let mut auth_confirmed = false;
        let mut pending_screen_auth: Option<Instant> = None;
        let mut unsupported = false;
        let mut urgent = false;
        let mut reported_none = false;
        let mut reported_cap = false;
        // How this launch rejected its account: once, so a session that sits
        // on its limited account doesn't escalate the hold every period
        // (`Some(true)` for a limit, which a login or model error replaces).
        let mut rejected_as: Option<bool> = None;
        let mut target = None;
        let mut prepared_resume = None;
        let mut auth_seen: Option<Instant> = None;
        let mut rotated = false;
        let mut reported_resume = false;
        let mut wake = Wake::new(wake_seed);
        let mut reset_log = None;
        wake.poke(&mut reset_log, store, provider);
        let status = loop {
            // Whether the screen showed a limit this tick; for Claude, its
            // transcript decides whether that is live (see `limit_seen`).
            let mut screen_limit = crate::terminal::ScreenLimits::default();
            // Keystrokes and redraws go through as they arrive; the bookkeeping
            // below only runs between these 250ms windows.
            if let Some(terminal) = &mut terminal {
                let deadline = Instant::now() + Duration::from_millis(250);
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    // While login errors are held, look at the transcript
                    // every QUIET_STEP to know closely when it changed.
                    let check_quiet = terminal.quiet_auth && quiet.needs_check();
                    let step = if check_quiet {
                        left.min(QUIET_STEP)
                    } else {
                        left
                    };
                    // Round up so an idle poll reaches the bookkeeping deadline.
                    let wait_ms = step.as_nanos().div_ceil(1_000_000) as i32;
                    screen_limit.merge(terminal.pump_child_signals(wait_ms, &mut child.0)?);
                    if check_quiet {
                        quiet.check();
                    }
                }
            }
            // The owner exchange runs off this thread so a slow owner never
            // freezes the terminal; apply its profiles once it lands.
            if syncing.as_ref().is_some_and(|s| s.is_finished())
                && syncing.take().unwrap().join().unwrap_or(false)
            {
                let _ = crate::refresh::for_run(store, &account);
                let _ = view.sync(store, &account);
            }
            if syncing.is_none() && now() >= next_sync {
                next_sync = now().saturating_add(30);
                syncing = background_poll(store);
                if syncing.is_none() {
                    let _ = crate::refresh::for_run(store, &account);
                    let _ = view.sync(store, &account);
                }
            }
            // A refresh hands the new token to this view at once; this tick
            // also catches missed hand-outs and native/shared MCP OAuth edits
            // within 250ms instead of waiting for the 30s sync interval.
            if view.needs_sync(store, &account) {
                let _ = view.sync(store, &account);
            }
            let fresh_screen_auth = terminal.as_mut().is_some_and(Terminal::take_screen_auth);
            if fresh_screen_auth {
                pending_screen_auth = Some(Instant::now());
            }
            if let Some(tracker) = &mut tracker {
                // Refresh while the provider still owns its descriptors. A
                // diagnostic can be followed immediately by provider exit.
                let fresh = (screen_limit.any() && !limited)
                    || (fresh_screen_auth && auth_seen.is_none())
                    || pending_agy_prompt
                        .as_ref()
                        .is_some_and(|pending| pending.presence_seen.is_none())
                    || terminal
                        .as_ref()
                        .is_some_and(|t| t.model_unsupported && !unsupported);
                let observed = if fresh {
                    tracker.observe_now(child.0.id())
                } else {
                    tracker.observe(child.0.id())
                };
                hiccups.note("tracking the conversation", observed);
                if let Some(term_id) = &herdr_terminal
                    && let Some(live_id) = tracker.live_id(child.0.id())
                    && herdr_synced.as_deref() != Some(live_id)
                {
                    let id_owned = live_id.to_owned();
                    sync_herdr_session(term_id.clone(), supervisor, provider, id_owned.clone());
                    herdr_synced = Some(id_owned);
                }
            }
            if let (Some(pending), Some(tracker), Some(terminal)) =
                (&mut pending_agy_prompt, &tracker, &mut terminal)
            {
                if terminal.input_activity().last_forwarded.is_some()
                    || pending.armed_at.elapsed() >= AGY_PROMPT_TIMEOUT
                {
                    pending_agy_prompt = None;
                } else if tracker.agy_presence_held(child.0.id(), &pending.id) {
                    let seen = *pending.presence_seen.get_or_insert_with(Instant::now);
                    if seen.elapsed() >= AGY_PROMPT_SETTLE {
                        let prompt = pending.prompt.clone();
                        pending_agy_prompt = None;
                        if hiccups
                            .note(
                                "injecting agy resume prompt",
                                terminal.write_prompt(&prompt),
                            )
                            .is_some()
                        {
                            agy_prompt_sent = true;
                        }
                    }
                }
            }
            let expecting_work = initial_prompt || pending_agy_prompt.is_some() || agy_prompt_sent;
            agy_third_party |= screen_limit.agy_third_party;
            if !limited {
                limited = limit_seen(
                    store,
                    &account,
                    &mut limits,
                    tracker.as_ref(),
                    screen_limit,
                    terminal.as_ref(),
                    Moment {
                        exited: None,
                        launched: launched.as_deref(),
                        expecting_work,
                    },
                );
            }
            if let Some(terminal) = &mut terminal {
                quiet.apply(terminal, tracker.as_ref());
                if terminal.take_screen_auth() {
                    pending_screen_auth = Some(Instant::now());
                }
            }
            if let Some(status) = child.0.try_wait().safe("cannot wait for provider")? {
                break status;
            }
            // Quota observations rank future launches, but cannot establish
            // that an interactive provider is idle. Never cancel active tools
            // merely because cached quota crossed a threshold.
            if !unsupported
                && provider == Provider::Codex
                && terminal.as_ref().is_some_and(|t| t.model_unsupported)
            {
                unsupported = true;
                urgent = true;
                models.reject(&account);
                eprintln!(
                    "aswap: current account rejected the session model; looking for a compatible account"
                );
            }
            if pending_screen_auth.is_some_and(|at| at.elapsed() >= AUTH_SETTLE) {
                pending_screen_auth = None;
            }
            let screen_auth = pending_screen_auth.is_some();
            if !auth_confirmed {
                auth_confirmed = auth_seen_live(
                    store,
                    &account,
                    &mut limits,
                    tracker.as_ref(),
                    terminal.as_ref(),
                    screen_auth,
                    resumed,
                    launched.as_deref(),
                    false,
                );
            }
            let auth_failed = !expired && auth_confirmed;
            if auth_failed && auth_seen.is_none() {
                auth_seen = Some(Instant::now());
                if !settle.is_zero() && syncing.is_none() {
                    syncing = immediate_poll(store);
                }
            }
            wake.poke(&mut reset_log, store, provider);
            // A confirmed limit, or a notice that came with a rotated login
            // (that only reloads the same account; never a switch).
            let quota_rotation = (limited || limits.rotated_notice())
                && !auth_failed
                && !expired
                && provider == Provider::Codex
                && rejected_as.is_none()
                && wake.due(now());
            if !pass
                && !unsupported
                && auth_restarts < AUTH_RESTARTS
                && (quota_rotation || (auth_failed && !limited))
                && !restarts.capped()
                && rotated_since(store, &account, launched.as_deref())
                && (!quota_rotation || current_quota_available(store, &account))
            {
                // The provider errored using an older login. Keep it alive
                // until we know the exact conversation and can hand over auth.
                match prepare_live_resume(
                    store,
                    provider,
                    auto_args.as_ref().unwrap(),
                    tracker.as_mut().unwrap(),
                    child.0.id(),
                )
                .and_then(|args| {
                    view.sync(store, &account)?;
                    Ok(args)
                }) {
                    Ok(args) => {
                        rotated = true;
                        prepared_resume = Some(args);
                        break stop(&mut child.0)?;
                    }
                    Err(err) => {
                        if !reported_resume {
                            eprintln!("aswap: {err}; keeping the current provider running");
                            reported_resume = true;
                        }
                    }
                }
                continue;
            }
            if auth_failed && auth_seen.is_some_and(|at| at.elapsed() >= settle) {
                expired = true;
                urgent = true;
                let expected = (auth_restarts < AUTH_RESTARTS)
                    .then_some(launched.as_deref())
                    .flatten();
                hiccups.note(
                    "recording the expired login",
                    usage::mark_auth_expired_for(store, &account, expected),
                );
                eprintln!(
                    "aswap: login expired for {provider}:{}; looking for another eligible account",
                    account.label
                );
            }
            if auto && (limited || expired || unsupported) && (urgent || wake.due(now())) {
                urgent = false;
                let decided = (|| -> Result<Option<Account>> {
                    let limit = !expired && !unsupported;
                    if rejected_as.is_none() || (rejected_as == Some(true) && !limit) {
                        rejected.reject(store, &account, limit)?;
                        if limit {
                            if provider == Provider::Agy && agy_third_party {
                                usage::mark_agy_family_limited(
                                    store,
                                    &account,
                                    crate::agy::Family::ThirdParty,
                                )?;
                            } else {
                                usage::mark_limited(store, &account)?;
                            }
                        }
                        rejected_as = Some(limit);
                    }
                    view.sync(store, &account)?;
                    // At a switch only: resume the model the session last ran.
                    models.follow(
                        tracker
                            .as_ref()
                            .and_then(|t| t.rollout())
                            .and_then(crate::session::rollout_model),
                        auto_args.as_mut().map(|a| &mut a.sticky),
                    );
                    if provider == Provider::Agy {
                        models.follow_agy(
                            tracker
                                .as_ref()
                                .and_then(|t| t.transcript())
                                .and_then(|p| crate::agy::transcript_model(&p)),
                        );
                        if agy_third_party {
                            models.set_agy_family(crate::agy::Family::ThirdParty);
                        }
                    }
                    let (entries, settings) = observations(store, provider)?;
                    wake.schedule(&entries, rejected.next_lapse(now()), now());
                    let entries = models.filter(store, &account.label, entries);
                    let entries = if provider == Provider::Agy {
                        renew_one_agy(
                            store,
                            &mut models,
                            &account.label,
                            &settings,
                            pinned,
                            entries,
                        )
                    } else {
                        entries
                    };
                    trace_recovery(
                        store,
                        &account,
                        launched.as_deref(),
                        &entries,
                        &settings,
                        "live recovery",
                        now(),
                    );
                    let entries =
                        rejected.filter(store, &account.label, settings.threshold, entries);
                    Ok(
                        recovery_target(&account.label, &entries, &settings, now(), pinned)
                            .cloned(),
                    )
                })();
                // An unreadable store leaves the decision to the next tick.
                let decided = hiccups.note("choosing another account", decided);
                if let Some(choice) = &decided {
                    target = choice.clone();
                } else {
                    target = None;
                    wake.retry(now());
                }
                if decided.is_some() && target.is_none() && !reported_none {
                    models.report_none();
                    reported_none = true;
                }
                if limited && !expired && !unsupported && target.is_none() && decided.is_some() {
                    wake.report(provider, &account.label, now());
                }
            }
            // Once an eligible target is chosen, retry resume-ID discovery
            // promptly each tick (pure local check) rather than stalling behind
            // a long quota-reset wake if the session transcript appears late.
            // A one-shot call is never stopped midway: its exit decides (`pass`).
            if auto && (limited || expired || unsupported) && target.is_some() {
                if !restarts.capped() && !pass {
                    match prepare_live_resume(
                        store,
                        provider,
                        auto_args.as_ref().unwrap(),
                        tracker.as_mut().unwrap(),
                        child.0.id(),
                    ) {
                        Ok(args) => {
                            prepared_resume = Some(args);
                            break stop(&mut child.0)?;
                        }
                        Err(err) => {
                            if !reported_resume {
                                eprintln!("aswap: {err}; keeping the current provider running");
                                reported_resume = true;
                            }
                        }
                    }
                } else if restarts.capped() && !reported_cap {
                    eprintln!(
                        "aswap: usage-limit resume is waiting for the eight-restarts-per-hour cap"
                    );
                    reported_cap = true;
                }
            }
            if terminal.is_none() {
                std::thread::sleep(Duration::from_millis(250));
            }
        };
        drop(child);
        hiccups.running = false;
        let mut exit_screen_auth = pending_screen_auth
            .take()
            .is_some_and(|at| at.elapsed() < AUTH_SETTLE);
        if let Some(terminal) = &mut terminal {
            let screen_limit = terminal.child_exit_signals()?;
            agy_third_party |= screen_limit.agy_third_party;
            // Refresh only for Claude transcript detection or unresolved held errors.
            let needs_transcript = ((!limited || !auth_confirmed) && provider == Provider::Claude)
                || (terminal.quiet_auth
                    && !terminal.held_auth.is_empty()
                    && quiet.transcript.is_none());
            if needs_transcript && let Some(tracker) = &mut tracker {
                tracker.transcript_now();
            }
            if !limited {
                let expecting_work =
                    initial_prompt || pending_agy_prompt.is_some() || agy_prompt_sent;
                limited = limit_seen(
                    store,
                    &account,
                    &mut limits,
                    tracker.as_ref(),
                    screen_limit,
                    Some(terminal),
                    Moment {
                        exited: Some(!status.success()),
                        launched: launched.as_deref(),
                        expecting_work,
                    },
                );
            }
            quiet.apply(terminal, tracker.as_ref());
            exit_screen_auth |= terminal.take_screen_auth();
        }
        hiccups.note(
            "saving the provider's view",
            view.sync_last(store, &account),
        );
        if !auto {
            return Ok(status.code().unwrap_or(1));
        }
        if !auth_confirmed {
            auth_confirmed = auth_seen_live(
                store,
                &account,
                &mut limits,
                tracker.as_ref(),
                terminal.as_ref(),
                exit_screen_auth,
                resumed,
                launched.as_deref(),
                true,
            );
        }
        let auth_failed = auth_confirmed;
        unsupported |=
            provider == Provider::Codex && terminal.as_ref().is_some_and(|t| t.model_unsupported);
        if auth_failed
            && !rotated
            && !expired
            && !limited
            && !unsupported
            && auth_restarts < AUTH_RESTARTS
            && !restarts.capped()
        {
            if !settle.is_zero() && syncing.is_none() {
                syncing = immediate_poll(store);
            }
            let deadline = auth_seen.unwrap_or_else(Instant::now) + settle;
            rotated = rotation_by(store, &account, launched.as_deref(), deadline);
        }
        if (limited || limits.rotated_notice())
            && provider == Provider::Codex
            && !rotated
            && !expired
            && !auth_failed
            && !unsupported
            && rejected_as.is_none()
            && auth_restarts < AUTH_RESTARTS
            && !restarts.capped()
            && rotated_since(store, &account, launched.as_deref())
            && current_quota_available(store, &account)
        {
            rotated = true;
        }
        if rotated
            && patiently("checking account reservation", || {
                let _lock = store.lock()?;
                let state = store.load()?;
                Ok(state
                    .auto
                    .get(&provider)
                    .is_none_or(|settings| settings.allows(&account.label, pinned)))
            })?
        {
            store::set_patience(PREPARE_PATIENCE);
            if pass && (status.success() || !terminal.as_ref().is_some_and(Terminal::may_rerun)) {
                return Ok(status.code().unwrap_or(1));
            }
            let resume = match prepared_resume.take() {
                _ if pass => PreparedResume {
                    args: first_args.clone(),
                    agy_prompt: None,
                },
                Some(prepared) => prepared,
                None => prepare_resume(
                    store,
                    provider,
                    auto_args.as_ref().unwrap(),
                    tracker.as_ref().unwrap(),
                )?,
            };
            eprintln!(
                "aswap: {provider}:{} got a new token after this provider started; resuming on the same account",
                account.label
            );
            let _ = crate::refresh::for_run(store, &account);
            patiently("handing over the new token", || view.sync(store, &account))?;
            omit_one_shot(auto_args.as_ref().unwrap(), &mut terminal)?;
            switch_slot(store, &mut gate, &mut terminal)?;
            launch_args = resume.args;
            next_agy_prompt = resume.agy_prompt;
            switches += 1;
            restarts.record();
            auth_restarts += 1;
            continue;
        }
        expired |= auth_failed;
        if unsupported {
            models.reject(&account);
        }
        if status.success() && target.is_none() && !expired && !unsupported {
            return Ok(0);
        }
        // A one-shot call that finished, or that already began its answer,
        // ends as the provider did: a caller never gets two answers.
        if pass && (status.success() || !terminal.as_ref().is_some_and(Terminal::may_rerun)) {
            return Ok(status.code().unwrap_or(1));
        }
        let did_limit = limited || expired || unsupported;
        // The provider is gone: wait out store trouble rather than give up
        // the session.
        store::set_patience(PREPARE_PATIENCE);
        if did_limit {
            let limit = !expired && !unsupported;
            if rejected_as.is_none() || (rejected_as == Some(true) && !limit) {
                let recorded = hiccups.note(
                    "rejecting the account",
                    rejected.reject(store, &account, limit),
                );
                if recorded.is_some() {
                    rejected_as = Some(limit);
                    if limit {
                        let mark = if provider == Provider::Agy && agy_third_party {
                            usage::mark_agy_family_limited(
                                store,
                                &account,
                                crate::agy::Family::ThirdParty,
                            )
                        } else {
                            usage::mark_limited(store, &account)
                        };
                        hiccups.note("recording the limit", mark);
                    }
                }
            }
            if expired {
                let expected = (auth_restarts < AUTH_RESTARTS)
                    .then_some(launched.as_deref())
                    .flatten();
                hiccups.note(
                    "recording the expired login",
                    usage::mark_auth_expired_for(store, &account, expected),
                );
                eprintln!(
                    "aswap: login expired for {provider}:{}; selecting another account",
                    account.label
                );
            }
            if target.is_none() {
                let decided = (|| -> Result<Option<Account>> {
                    // At a switch only: resume the model the session last ran.
                    models.follow(
                        tracker
                            .as_ref()
                            .and_then(|t| t.rollout())
                            .and_then(crate::session::rollout_model),
                        auto_args.as_mut().map(|a| &mut a.sticky),
                    );
                    if provider == Provider::Agy {
                        models.follow_agy(
                            tracker
                                .as_ref()
                                .and_then(|t| t.transcript())
                                .and_then(|p| crate::agy::transcript_model(&p)),
                        );
                        if agy_third_party {
                            models.set_agy_family(crate::agy::Family::ThirdParty);
                        }
                    }
                    let (entries, settings) = observations(store, provider)?;
                    wake.schedule(&entries, rejected.next_lapse(now()), now());
                    let entries = models.filter(store, &account.label, entries);
                    let entries = if provider == Provider::Agy {
                        renew_one_agy(
                            store,
                            &mut models,
                            &account.label,
                            &settings,
                            pinned,
                            entries,
                        )
                    } else {
                        entries
                    };
                    trace_recovery(
                        store,
                        &account,
                        launched.as_deref(),
                        &entries,
                        &settings,
                        "exit recovery",
                        now(),
                    );
                    let entries =
                        rejected.filter(store, &account.label, settings.threshold, entries);
                    Ok(
                        recovery_target(&account.label, &entries, &settings, now(), pinned)
                            .cloned(),
                    )
                })();
                // Keep the decision that stopped the provider if this one fails.
                if let Some(choice) = hiccups.note("choosing another account", decided) {
                    target = choice.or(target);
                }
                // A limit first confirmed by the exit (an early Codex notice)
                // explains a missing model fit here, as a live one does above.
                if target.is_none() && limited && !reported_none {
                    models.report_none();
                }
            }
        }
        // Resume the same interactive history; never replay command arguments.
        // Bound restarts even if provider observations are misleading.
        let quota_wait = limited && !expired && !unsupported;
        if (!did_limit && target.is_none()) || (!quota_wait && restarts.capped()) {
            return Ok(status.code().unwrap_or(1));
        }
        if target.is_none() && !quota_wait {
            models.report_none();
            return Ok(status.code().filter(|code| *code != 0).unwrap_or(1));
        }
        let resume = match prepared_resume {
            // The same call, with the same input, on the next account.
            _ if pass => PreparedResume {
                args: first_args.clone(),
                agy_prompt: None,
            },
            Some(prepared) => prepared,
            None => prepare_resume(
                store,
                provider,
                auto_args.as_ref().unwrap(),
                tracker.as_ref().unwrap(),
            )?,
        };
        // A CLI may exit on a limit instead of leaving a dialog open. Keep
        // the supervisor and exact resume argv until any account recovers.
        // No account has room: this supervisor may redeem a reset itself,
        // once as it starts waiting and then at each check.
        let mut reset_now = true;
        let (next, next_lease, fallback) = loop {
            while quota_wait && (target.is_none() || restarts.capped()) {
                wake.poke(&mut reset_log, store, provider);
                if reset_now && target.is_none() {
                    reset_now = false;
                    reset_step(store, provider);
                }
                if wake.due(now()) {
                    let decided = (|| -> Result<Option<Account>> {
                        if rejected_as.is_none() {
                            rejected.reject(store, &account, true)?;
                            if provider == Provider::Agy && agy_third_party {
                                usage::mark_agy_family_limited(
                                    store,
                                    &account,
                                    crate::agy::Family::ThirdParty,
                                )?;
                            } else {
                                usage::mark_limited(store, &account)?;
                            }
                            rejected_as = Some(true);
                        }
                        if target.is_none() {
                            reset_step(store, provider);
                        }
                        // At a switch only: resume the model the session last ran.
                        models.follow(
                            tracker
                                .as_ref()
                                .and_then(|t| t.rollout())
                                .and_then(crate::session::rollout_model),
                            auto_args.as_mut().map(|a| &mut a.sticky),
                        );
                        if provider == Provider::Agy {
                            models.follow_agy(
                                tracker
                                    .as_ref()
                                    .and_then(|t| t.transcript())
                                    .and_then(|p| crate::agy::transcript_model(&p)),
                            );
                            if agy_third_party {
                                models.set_agy_family(crate::agy::Family::ThirdParty);
                            }
                        }
                        let (entries, settings) = observations(store, provider)?;
                        wake.schedule(&entries, rejected.next_lapse(now()), now());
                        let entries = models.filter(store, &account.label, entries);
                        let entries = if provider == Provider::Agy {
                            renew_one_agy(
                                store,
                                &mut models,
                                &account.label,
                                &settings,
                                pinned,
                                entries,
                            )
                        } else {
                            entries
                        };
                        trace_recovery(
                            store,
                            &account,
                            launched.as_deref(),
                            &entries,
                            &settings,
                            "waiting recovery",
                            now(),
                        );
                        let entries =
                            rejected.filter(store, &account.label, settings.threshold, entries);
                        Ok(
                            recovery_target(&account.label, &entries, &settings, now(), pinned)
                                .cloned(),
                        )
                    })();
                    if let Some(choice) = hiccups.note("waiting for usable quota", decided) {
                        target = choice;
                    } else {
                        wake.retry(now());
                    }
                }
                if target.is_none() {
                    wake.report(provider, &account.label, now());
                } else if restarts.capped() && !reported_cap {
                    eprintln!(
                        "aswap: usage-limit resume is waiting for the eight-restarts-per-hour cap"
                    );
                    reported_cap = true;
                }
                terminal
                    .as_mut()
                    .expect("auto terminal")
                    .wait_for_restart(250)?;
            }
            // At most one supervisor on this machine switches per interval;
            // the target is chosen below, once this one's turn comes.
            switch_slot(store, &mut gate, &mut terminal)?;
            // Eligibility can change after stopping the old provider. A lost
            // target is a normal wait outcome; store failures retain their own
            // retry policy. Neither permits launching a rejected account.
            let commit = || {
                let _lock = store.lock()?;
                let mut state = store.load()?;
                let settings = state.auto.get(&provider).cloned().unwrap_or_default();
                let at = now();
                let entries = models.filter_cached(
                    store,
                    &account.label,
                    entries_from_cache(store, provider)?,
                );
                trace_recovery(
                    store,
                    &account,
                    launched.as_deref(),
                    &entries,
                    &settings,
                    "commit recovery",
                    at,
                );
                let entries =
                    rejected.filter_at(store, &account.label, settings.threshold, entries, at);
                let Some(next) =
                    recovery_target(&account.label, &entries, &settings, at, pinned).cloned()
                else {
                    return Ok(None);
                };
                let next_lease = if next.label == account.label {
                    Arc::clone(&lease)
                } else if next.label == history_owner {
                    Arc::clone(history_lease.as_ref().expect("auto session history lease"))
                } else {
                    Arc::new(store.lease_locked(&next)?)
                };
                state.auto.entry(provider).or_default().last_switch = at;
                store.save(&state)?;
                rejected.resumed(store, &next, &state.accounts);
                let fallback = quota_fallback(&next, &entries, &settings, at, pinned);
                Ok(Some((next, next_lease, fallback)))
            };
            // Retried with the store lock released between attempts.
            let committed = store::retry_for(
                "switching accounts",
                COMMIT_PATIENCE,
                Duration::from_millis(200),
                commit,
            );
            match committed {
                Ok(Some(next)) => break next,
                // The grant is spent; the next attempt queues again.
                Ok(None) if quota_wait => {
                    eprintln!(
                        "aswap: quota recovery lost eligibility before commit; waiting for verified quota"
                    );
                }
                Err(err) if quota_wait => {
                    hiccups.note::<()>("committing quota recovery", Err(err));
                }
                Ok(None) => return Ok(status.code().filter(|code| *code != 0).unwrap_or(1)),
                Err(err) => return Err(err),
            }
            target = None;
            wake.retry(now());
        };
        report_quota_fallback(&next, fallback);
        if pass {
            eprintln!(
                "aswap: {provider}:{} stopped before answering; running the same call on {provider}:{}",
                account.label, next.label
            );
        } else if quota_wait {
            eprintln!(
                "aswap: quota available on {provider}:{}; resuming the same session{}",
                next.label,
                if next.label == account.label {
                    " on the current account"
                } else {
                    ""
                }
            );
        }
        drop(lease);
        account = next;
        lease = next_lease;
        let _ = crate::refresh::for_run(store, &account);
        patiently("preparing the provider's view", || {
            view.select(store, &account)
        })?;
        hiccups.note("recording the session's view", lease.view(&view.path));
        omit_one_shot(auto_args.as_ref().unwrap(), &mut terminal)?;
        launch_args = resume.args;
        next_agy_prompt = resume.agy_prompt;
        switches += 1;
        restarts.record();
    }
}

/// Wait for this machine's switch slot (see `switch_gate`) with the provider
/// stopped, keeping the terminal responsive. Every supervisor restart passes
/// here: account switches, returns to a recovered account and resumes on a
/// rotated token. Initial launches do not.
fn switch_slot(
    store: &Store,
    gate: &mut SwitchGate,
    terminal: &mut Option<Terminal>,
) -> Result<()> {
    // An unreadable setting keeps the default rather than end the session.
    let seconds = store
        .lock()
        .and_then(|_lock| store.load())
        .map_or(crate::switch_gate::DEFAULT_INTERVAL_SECONDS, |state| {
            state.switch_interval_seconds
        });
    let interval = Duration::from_secs(seconds.min(store::MAX_SWITCH_INTERVAL));
    gate.acquire(interval, |pause| match terminal {
        Some(terminal) => {
            terminal.wait_for_restart(i32::try_from(pause.as_millis()).unwrap_or(i32::MAX))
        }
        None => {
            std::thread::sleep(pause);
            Ok(())
        }
    })
}

fn launch_seed(
    store: &Store,
    state: &store::State,
    provider: Provider,
    pinned: Option<&str>,
    auto: bool,
) -> Result<Account> {
    let selected = store.account(state, provider, pinned)?;
    let Some(settings) = state.auto.get(&provider) else {
        return Ok(selected);
    };
    if !auto || settings.allows(&selected.label, pinned) {
        return Ok(selected);
    }
    state
        .accounts
        .iter()
        .find(|account| account.provider == provider && settings.allows(&account.label, pinned))
        .cloned()
        .ok_or(crate::Error(
            "no unreserved account available for automatic launch",
        ))
}
/// How long store I/O retries while no provider runs (preparing a launch or a
/// restart), and while one does (then its bookkeeping retries next tick).
const PREPARE_PATIENCE: Duration = Duration::from_secs(600);
const SUPERVISE_PATIENCE: Duration = Duration::from_secs(1);
/// How long store I/O at commit is retried before returning to quota waiting.
const COMMIT_PATIENCE: Duration = Duration::from_secs(60);
/// Retry a step that takes and releases the store lock itself, for as long
/// as no provider runs: under the lock, store I/O gives up within seconds so
/// other sessions are never held up, and the waiting happens here, between
/// attempts, with the lock released.
fn patiently<T>(what: &str, op: impl FnMut() -> Result<T>) -> Result<T> {
    store::retry_for(what, PREPARE_PATIENCE, Duration::from_millis(200), op)
}
/// Store trouble met while supervising a provider: reported once per kind
/// per launch, never fatal to the provider.
struct Hiccups {
    seen: std::collections::BTreeSet<&'static str>,
    /// Whether the provider is still running (it only affects the report).
    running: bool,
}
impl Default for Hiccups {
    fn default() -> Self {
        Self {
            seen: Default::default(),
            running: true,
        }
    }
}
impl Hiccups {
    fn note<T>(&mut self, what: &'static str, result: Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(err) => {
                if self.seen.insert(what) {
                    let then = if self.running {
                        "the provider keeps running"
                    } else {
                        "carrying on without it"
                    };
                    eprintln!("aswap: {what} failed ({err}); {then}");
                }
                None
            }
        }
    }
}
/// When a limit check happens: while the provider runs (`exited` None) or
/// after it exited (`Some(failed)`), with the login it was launched with.
struct Moment<'a> {
    exited: Option<bool>,
    launched: Option<&'a [u8]>,
    expecting_work: bool,
}
/// Claude usually confirms limits in its transcript. Its active limit menu
/// and compaction failure can also be corroborated by the account's quota.
/// A Codex notice right after a launch or resume needs its quota to agree.
fn limit_seen(
    store: &Store,
    account: &Account,
    limits: &mut crate::limits::Limits,
    tracker: Option<&crate::session::Tracker>,
    screen: crate::terminal::ScreenLimits,
    terminal: Option<&Terminal>,
    moment: Moment,
) -> bool {
    let exited = moment.exited.is_some();
    let failed = moment.exited == Some(true);
    let cancelled = || terminal.is_some_and(|t| t.interrupted() || t.user_interrupted());
    let fresh = || {
        // Off the terminal thread: a provider read, never a cache.
        let (tx, rx) = std::sync::mpsc::channel();
        let (store, account) = (store.clone(), account.clone());
        std::thread::spawn(move || {
            let reading = usage::fresh_read(&store, &account);
            let _ = tx.send(reading);
        });
        rx
    };
    let notice =
        screen.notice || (failed && terminal.is_some_and(Terminal::notice_in_final_screen));
    if account.provider == Provider::Agy {
        // The reading updates status; the notice itself decides the limit.
        limits.observe_agy_quota(notice, failed, fresh, cancelled);
        let progressed = |at: Instant, wall: std::time::SystemTime| {
            let typed = terminal
                .and_then(|t| t.input_activity().last_forwarded)
                .is_some_and(|input| input > at);
            let worked = tracker
                .and_then(crate::session::Tracker::transcript)
                .is_some_and(|path| crate::agy::worked_since(&path, wall));
            typed || worked
        };
        // A new turn of this run: a prompt agy accepted, which its transcript
        // logs as a user turn after the launch. Forwarded bytes alone are no
        // turn: terminal query replies, focus and mouse reports, unsubmitted
        // typing.
        let turned = |launched: std::time::SystemTime| {
            tracker
                .and_then(crate::session::Tracker::transcript)
                .is_some_and(|path| crate::agy::user_turn_since(&path, launched))
        };
        return limits.check_agy(
            screen.notice,
            failed,
            moment.expecting_work,
            turned,
            progressed,
        );
    }
    // A notice counts once a fresh quota read confirms it.
    let gate = |limits: &mut crate::limits::Limits, rotated: bool| {
        limits.check_codex(
            notice,
            failed,
            || rotated && rotated_since(store, account, moment.launched),
            fresh,
            cancelled,
            now,
        )
    };
    if account.provider == Provider::Codex {
        return gate(limits, true);
    }
    if account.provider != Provider::Claude {
        return screen.notice;
    }
    // Claude's transcript records its limits; the screen alone (no known
    // transcript) is only a trigger, confirmed by a fresh quota read like
    // Codex's, so a quoted notice never switches a healthy account.
    if tracker.is_some() && limits.check(tracker, false, exited) {
        return true;
    }
    if !limits.transcript_known() && gate(limits, false) {
        return true;
    }
    limits.check_quota(
        screen,
        || terminal.map(Terminal::input_activity).unwrap_or_default(),
        || usage::cached(store, account).ok(),
        now,
    )
}
/// Whether Claude's shared `projects/` history already contains any `.jsonl`
/// transcript file that an ID-less `--continue` or picker `--resume` could
/// replay before `Tracker` learns the session ID.
fn claude_has_existing_transcripts(store: &Store) -> bool {
    let Ok(home) = store.provider_home(Provider::Claude) else {
        return false;
    };
    let Ok(projects) = std::fs::read_dir(home.join("projects")) else {
        return false;
    };
    for project in projects.flatten() {
        let Ok(kind) = project.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(project.path()) else {
            continue;
        };
        if entries
            .flatten()
            .any(|e| e.path().extension().is_some_and(|ext| ext == "jsonl"))
        {
            return true;
        }
    }
    false
}

/// Whether the provider hit a live authentication failure on this launch.
///
/// For Claude, mirrors [`limit_seen`]: Claude records every live API auth
/// failure as `{"isApiErrorMessage": true, "error": "authentication_failed"}`
/// in its transcript (main or subagent). Once a transcript is known or a
/// session is resuming existing history, raw PTY text is never trusted on its
/// own because Claude's Ink TUI re-renders historical `Login expired` lines
/// across turns, spinner frames, and terminal resizes until new output scrolls
/// them off-screen. Screen-only Claude auth notices with a known/resumed
/// transcript count only when corroborated by local/cached access-token expiry
/// matching the launched credentials.
#[allow(clippy::too_many_arguments)]
fn auth_seen_live(
    store: &Store,
    account: &Account,
    limits: &mut crate::limits::Limits,
    tracker: Option<&crate::session::Tracker>,
    terminal: Option<&Terminal>,
    screen_auth: bool,
    resumed: bool,
    launched: Option<&[u8]>,
    exited: bool,
) -> bool {
    if account.provider != Provider::Claude {
        return terminal.is_some_and(|t| t.auth_expired);
    }
    if tracker.is_some() && limits.check_auth(tracker, exited) {
        return true;
    }
    if !limits.transcript_known() && !resumed {
        return terminal.is_some_and(|t| t.auth_expired);
    }
    screen_auth && usage::cached_access_auth_expired(store, account, launched, now())
}

/// Same-account restarts after a provider error that followed a token rotation.
const AUTH_RESTARTS: u32 = 3;
/// How long a follower waits for the owner's rotated token after a login error.
const AUTH_SETTLE: Duration = Duration::from_secs(10);
/// A held login error read this long after a restarted provider records its
/// resume prompt is live. Its redraw is written before the prompt and read
/// at once; a live failure needs an API call and a refresh attempt after.
const RESUME_LIVE: Duration = Duration::from_millis(50);
/// Stop holding login errors this long after launch if the transcript never
/// changes; what was held by then is taken for the redraw.
const RESUME_QUIET: Duration = Duration::from_secs(10);
const QUIET_STEP: Duration = Duration::from_millis(25);
/// Maximum transcript data read once when the path is learned after launch.
const QUIET_HISTORY: u64 = 1024 * 1024;

/// Claude Code appends non-turn metadata lines (e.g. `session-owner`,
/// `permission-mode`, `mode`, `atis-latch`) to a resumed transcript during
/// startup before any user prompt or API call. Those writes must not end the
/// redraw quiet window early.
fn is_startup_metadata_line(line: &[u8]) -> bool {
    let Ok(entry) = serde_json::from_slice::<serde_json::Value>(line) else {
        return false;
    };
    entry
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| {
            matches!(
                kind,
                "session-owner"
                    | "permission-mode"
                    | "mode"
                    | "atis-latch"
                    | "ai-title"
                    | "last-prompt"
                    | "api-request-route"
            )
        })
}

/// Returns `(first_turn_time_since_launch, last_complete_newline_offset)`.
fn first_transcript_write(path: &Path, since: SystemTime) -> (Option<SystemTime>, u64) {
    let Ok(mut file) = File::open(path) else {
        return (None, 0);
    };
    let Ok(metadata) = file.metadata() else {
        return (None, 0);
    };
    let file_len = metadata.len();
    let offset = metadata
        .created()
        .ok()
        .filter(|at| *at >= since)
        .map_or_else(|| file_len.saturating_sub(QUIET_HISTORY), |_| 0);
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return (None, 0);
    }
    let mut bytes = Vec::new();
    if file.take(QUIET_HISTORY).read_to_end(&mut bytes).is_err() {
        return (None, 0);
    }
    let complete_offset = bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(offset, |last_nl| {
            offset.saturating_add((last_nl + 1) as u64)
        });
    let Some(modified) = metadata.modified().ok().filter(|at| *at >= since) else {
        return (None, complete_offset);
    };
    let created = metadata.created().ok().filter(|at| *at >= since);
    let mut saw_historical_or_metadata = false;
    let mut saw_unparsed_or_untimed_turn = false;
    let mut recorded = None;
    for line in bytes
        .split_inclusive(|byte| *byte == b'\n')
        .skip(usize::from(offset != 0))
    {
        let Some(trimmed) = line.strip_suffix(b"\n") else {
            continue;
        };
        if trimmed.is_empty() {
            continue;
        }
        if is_startup_metadata_line(trimmed) {
            saw_historical_or_metadata = true;
            continue;
        }
        if let Ok(entry) = serde_json::from_slice::<serde_json::Value>(trimmed) {
            if let Some(timestamp) = entry.get("timestamp").and_then(serde_json::Value::as_str)
                && let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(timestamp)
            {
                let at = SystemTime::from(parsed);
                if at >= since {
                    if recorded.is_none() {
                        recorded = Some(at);
                    }
                } else {
                    saw_historical_or_metadata = true;
                }
            } else {
                saw_unparsed_or_untimed_turn = true;
            }
        } else {
            saw_unparsed_or_untimed_turn = true;
        }
    }
    if let Some(at) = recorded {
        return (Some(at), complete_offset);
    }
    // An existing transcript modified since launch whose complete lines in the
    // recent tail are only historical turns and/or Claude startup metadata
    // (including when an incomplete metadata row is still mid-flush) has NOT
    // recorded a new turn yet.
    if created.is_none() && saw_historical_or_metadata && !saw_unparsed_or_untimed_turn {
        return (None, complete_offset);
    }
    // A newly created file can also mark its first write on filesystems
    // with birth times. With neither signal, use the observed mtime.
    (Some(created.unwrap_or(modified)), complete_offset)
}

/// Whether complete newline-terminated lines newly appended to `path` after
/// `offset` contain a non-metadata transcript record. Incomplete trailing bytes
/// (mid-flush writes) are retained for the next check so a split metadata row
/// is never misclassified as malformed JSON.
fn transcript_recorded_turn(path: &Path, offset: &mut u64) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    let len = meta.len();
    if len == *offset {
        return false;
    }
    let start = if len < *offset {
        0
    } else {
        (*offset).max(len.saturating_sub(QUIET_HISTORY))
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut bytes = Vec::new();
    if file.take(QUIET_HISTORY).read_to_end(&mut bytes).is_err() {
        return false;
    }
    let Some(last_nl) = bytes.iter().rposition(|&b| b == b'\n') else {
        return false;
    };
    let complete = &bytes[..=last_nl];
    *offset = start.saturating_add(complete.len() as u64);
    complete
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .any(|line| !is_startup_metadata_line(line))
}

/// Tells a restarted provider's redrawn login errors from live ones by when
/// they were read relative to the first change of its transcript since launch,
/// which is the resume prompt being recorded.
struct Quiet {
    since: Instant,
    since_wall: SystemTime,
    transcript: Option<std::path::PathBuf>,
    launch: Option<crate::shared::Stamp>,
    offset: u64,
    recorded: Option<Instant>,
}
impl Quiet {
    fn new(tracker: Option<&crate::session::Tracker>) -> Self {
        let transcript = tracker.and_then(|t| t.transcript());
        let offset = transcript
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len());
        Self {
            since: Instant::now(),
            since_wall: SystemTime::now(),
            launch: transcript.as_deref().and_then(crate::shared::stamp),
            offset,
            transcript,
            recorded: None,
        }
    }
    fn needs_check(&self) -> bool {
        self.recorded.is_none() && self.transcript.is_some()
    }
    /// Check the cached transcript's stamp without walking the history.
    fn check(&mut self) {
        if self.recorded.is_some() {
            return;
        }
        if let Some(path) = &self.transcript {
            let current = crate::shared::stamp(path);
            if current != self.launch {
                self.launch = current;
                if transcript_recorded_turn(path, &mut self.offset) {
                    self.recorded = Some(Instant::now());
                }
            }
        }
    }
    /// Count held login errors that are live, and stop holding once nothing
    /// read from now on can be part of the redraw.
    fn apply(&mut self, terminal: &mut Terminal, tracker: Option<&crate::session::Tracker>) {
        if !terminal.quiet_auth {
            return;
        }
        if self.transcript.is_none()
            && let Some(path) = tracker.and_then(crate::session::Tracker::transcript)
        {
            // The prompt may have been followed by more writes before this
            // lookup. Date it from the first record of this launch, and keep
            // `self.offset` at the last complete newline boundary so an
            // in-flight trailing metadata line is parsed whole once flushed.
            self.launch = crate::shared::stamp(&path);
            let (first, complete_offset) = first_transcript_write(&path, self.since_wall);
            self.offset = complete_offset;
            self.recorded = first
                .and_then(|at| at.duration_since(self.since_wall).ok())
                .map(|elapsed| (self.since + elapsed).min(Instant::now()));
            self.transcript = Some(path);
        }
        self.check();
        if let Some(recorded) = self.recorded {
            let live = recorded + RESUME_LIVE;
            if terminal.held_auth.iter().any(|at| *at > live) {
                terminal.mark_screen_auth();
            }
            if Instant::now() > live {
                terminal.quiet_auth = false;
            }
        } else if self.since.elapsed() >= RESUME_QUIET {
            terminal.quiet_auth = false;
        }
        if !terminal.quiet_auth {
            terminal.held_auth.clear();
        }
    }
}

#[cfg(test)]
mod quiet_tests {
    use super::*;
    use crate::session::Tracker;
    use std::{
        fs::{self, FileTimes},
        os::unix::fs::PermissionsExt,
    };

    #[test]
    fn a_redraw_just_after_the_prompt_stays_quiet() {
        let mut quiet = Quiet::new(None);
        let prompt = Instant::now() - 2 * RESUME_LIVE;
        quiet.recorded = Some(prompt);
        let mut terminal = Terminal::open().unwrap();
        terminal.quiet_auth = true;
        terminal.held_auth.push(prompt + Duration::from_millis(20));
        quiet.apply(&mut terminal, None);
        assert!(!terminal.auth_expired);

        terminal.quiet_auth = true;
        terminal
            .held_auth
            .push(prompt + RESUME_LIVE + Duration::from_millis(1));
        quiet.apply(&mut terminal, None);
        assert!(terminal.auth_expired);
    }

    #[test]
    fn chmod_does_not_make_a_redrawn_login_error_live() {
        let home = tempfile::tempdir().unwrap();
        let id = "11111111-2222-4333-8444-555555555555";
        let dir = home.path().join("projects/-synthetic");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let tracker = Tracker::new(Provider::Claude, home.path(), Some(id.into())).unwrap();
        let mut quiet = Quiet::new(Some(&tracker));
        let mut terminal = Terminal::open().unwrap();
        terminal.quiet_auth = true;

        std::thread::sleep(Duration::from_millis(5));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        quiet.check();
        std::thread::sleep(RESUME_LIVE + Duration::from_millis(10));
        terminal.held_auth.push(Instant::now());
        quiet.apply(&mut terminal, Some(&tracker));

        assert!(
            !terminal.auth_expired,
            "securing the transcript did not record the prompt"
        );
        assert!(terminal.quiet_auth);
    }

    #[test]
    fn a_login_failure_after_a_late_discovered_prompt_counts_at_exit() {
        let home = tempfile::tempdir().unwrap();
        let id = "11111111-2222-4333-8444-555555555555";
        let mut tracker = Tracker::new(Provider::Claude, home.path(), Some(id.into())).unwrap();
        let mut quiet = Quiet::new(Some(&tracker));
        let mut terminal = Terminal::open().unwrap();
        terminal.quiet_auth = true;
        quiet.since -= Duration::from_secs(2);
        quiet.since_wall -= Duration::from_secs(2);
        let pid = std::process::id();
        tracker.observe(pid).unwrap();
        assert!(tracker.transcript().is_none());

        let dir = home.path().join("projects/-synthetic");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        let prompt = Duration::from_millis(500);
        let error = Duration::from_millis(900);
        let since_wall = quiet.since_wall;
        let entry = |kind: &str, at| {
            serde_json::json!({"type": kind,
                "timestamp": chrono::DateTime::<chrono::Utc>::from(since_wall + at)
                    .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)})
        };
        std::fs::write(&path, format!("{}\n", entry("user", prompt))).unwrap();
        tracker.observe(pid).unwrap();
        assert!(tracker.transcript().is_none(), "the retry is still pending");
        quiet.apply(&mut terminal, Some(&tracker));

        let mut file = File::options().append(true).open(&path).unwrap();
        writeln!(file, "{}", entry("assistant", error)).unwrap();
        file.set_times(FileTimes::new().set_modified(quiet.since_wall + error))
            .unwrap();
        drop(file);
        terminal.held_auth.push(quiet.since + prompt);
        terminal
            .held_auth
            .push(quiet.since + error + Duration::from_millis(10));
        tracker.transcript_now();
        quiet.apply(&mut terminal, Some(&tracker));

        assert_eq!(quiet.recorded, Some(quiet.since + prompt));
        assert!(
            terminal.auth_expired,
            "the second error followed the prompt"
        );
    }

    #[test]
    fn split_metadata_writes_and_late_metadata_only_transcript_stay_quiet() {
        let home = tempfile::tempdir().unwrap();
        let id = "22222222-3333-4444-8555-666666666666";
        let dir = home.path().join("projects/-synthetic");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(
            &path,
            "{\"type\":\"user\",\"timestamp\":\"2026-01-01T00:00:00Z\"}\n",
        )
        .unwrap();

        // Case 1: Split write of a metadata row must NOT trigger recorded early.
        let tracker = Tracker::new(Provider::Claude, home.path(), Some(id.into())).unwrap();
        let mut quiet = Quiet::new(Some(&tracker));
        let mut terminal = Terminal::open().unwrap();
        terminal.quiet_auth = true;
        {
            let mut file = File::options().append(true).open(&path).unwrap();
            file.write_all(b"{\"type\":\"session-").unwrap();
        }
        quiet.check();
        assert!(
            quiet.recorded.is_none(),
            "incomplete metadata write must not record turn"
        );
        {
            let mut file = File::options().append(true).open(&path).unwrap();
            file.write_all(b"owner\"}\n").unwrap();
        }
        quiet.check();
        assert!(
            quiet.recorded.is_none(),
            "completed metadata row must not record turn"
        );

        // Case 2: Late discovery of an existing transcript modified ONLY by a
        // partial (mid-flush) metadata write must return None AND retain the
        // pre-partial complete-record offset so finishing the metadata row
        // later still does not falsely trigger a turn.
        std::thread::sleep(Duration::from_millis(20));
        let after_create = SystemTime::now();
        std::thread::sleep(Duration::from_millis(20));
        let complete_before = fs::metadata(&path).unwrap().len();
        {
            let mut file = File::options().append(true).open(&path).unwrap();
            file.write_all(b"{\"type\":\"permission-").unwrap();
        }
        let (first, mut complete_offset) = first_transcript_write(&path, after_create);
        assert!(
            first.is_none(),
            "incomplete metadata append after launch must not count as a turn"
        );
        assert_eq!(complete_offset, complete_before);
        {
            let mut file = File::options().append(true).open(&path).unwrap();
            file.write_all(b"mode\"}\n").unwrap();
        }
        assert!(
            !transcript_recorded_turn(&path, &mut complete_offset),
            "completing the late-discovered partial metadata row must stay quiet"
        );
    }
}

/// A digest of an auth file's access token: enough to tell that the token
/// changed, without keeping the token itself in memory.
fn access_print(provider: Provider, path: &std::path::Path) -> Option<Vec<u8>> {
    let auth: serde_json::Value = store::json_read(path).ok()?;
    let pointer = match provider {
        Provider::Claude => "/claudeAiOauth/accessToken",
        Provider::Codex => "/tokens/access_token",
        Provider::Agy => "/token/access_token",
    };
    let token = auth.pointer(pointer)?.as_str()?;
    Some(
        ring::digest::digest(&ring::digest::SHA256, token.as_bytes())
            .as_ref()
            .to_vec(),
    )
}
/// Whether the account's token differs from the one the provider started with.
/// Only then is a login error a rotation race rather than an expired account;
/// once a provider started with the current token also fails, it is real.
fn rotated_since(store: &Store, account: &Account, launched: Option<&[u8]>) -> bool {
    let Some(launched) = launched else {
        return false;
    };
    store
        .profile(account.provider, &account.label)
        .is_ok_and(|profile| {
            access_print(
                account.provider,
                &profile.join(account.provider.auth_file()),
            )
            .is_some_and(|now| now != launched)
        })
}

fn current_quota_available(store: &Store, account: &Account) -> bool {
    let Ok(cache) = usage::cached(store, account) else {
        return false;
    };
    let at = now();
    let available = cache.fetched_at != 0
        && at.saturating_sub(cache.fetched_at) < usage::TTL
        && cache.used(at).is_some_and(|used| used < 100.0);
    if trace_selection_enabled() {
        eprintln!(
            "aswap: selection=credential recovery credentials_changed_since_launch=true available={available}"
        );
        trace_candidate(account, &cache, 100.0, at);
    }
    available
}

/// A waiting supervisor's reset step, so a reset doesn't depend on a
/// monitor running. It is the monitor's own step (`reset::tick`): the same
/// mode, refresh-owner check, reset lock and journal, so monitors and
/// supervisors together spend at most one reset per decision. Failures are
/// reported and retried at the next check.
fn reset_step(store: &Store, provider: Provider) {
    match crate::reset::tick(store, provider) {
        Ok(step) => {
            if trace_selection_enabled() {
                eprintln!("aswap: reset step={step:?}");
            }
            if let Some(message) = step.as_ref().and_then(|s| s.message(now())) {
                eprintln!("{message}");
            }
        }
        Err(err) => {
            eprintln!("aswap: usage reset check failed ({err}); retrying at the next check")
        }
    }
}

fn trace_selection_enabled() -> bool {
    std::env::var("ASWAP_TRACE_SELECTION").as_deref() == Ok("1")
}

fn trace_recovery(
    store: &Store,
    account: &Account,
    launched: Option<&[u8]>,
    entries: &[(Account, usage::Cached)],
    settings: &store::Auto,
    stage: &str,
    at: u64,
) {
    if trace_selection_enabled() {
        trace_candidates(
            stage,
            entries,
            settings.threshold,
            at,
            Some(rotated_since(store, account, launched)),
        );
    }
}

fn trace_candidates(
    stage: &str,
    entries: &[(Account, usage::Cached)],
    threshold: f64,
    at: u64,
    changed: Option<bool>,
) {
    if !trace_selection_enabled() {
        return;
    }
    if let Some(changed) = changed {
        eprintln!("aswap: selection={stage} credentials_changed_since_launch={changed}");
    } else {
        eprintln!("aswap: selection={stage}");
    }
    for (account, cache) in entries {
        trace_candidate(account, cache, threshold, at);
    }
}

fn trace_candidate(account: &Account, cache: &usage::Cached, threshold: f64, at: u64) {
    let age = (cache.fetched_at != 0).then(|| at.saturating_sub(cache.fetched_at));
    let reason = match cache.error.as_deref() {
        Some("model-unavailable") => "model-unavailable",
        Some("provider-limit") => "provider-limit",
        Some(_) => "quota-read-failed",
        None if !cache.unverified_limits.is_empty() => "unverified-hard-limit",
        None if age.is_none_or(|age| age > 600) => "missing-or-stale-quota",
        None => match cache.used(at) {
            None => "missing-or-reset-window",
            Some(used) if used >= 100.0 => "quota-exhausted",
            Some(used) if used >= threshold => "at-or-above-soft-threshold",
            Some(_) => "quota-available",
        },
    };
    // Window names and cached error strings can come from stored data. Only
    // emit numeric window fields and the classifications above.
    let windows: Vec<_> = cache
        .usage
        .windows
        .iter()
        .map(|window| {
            (
                window.duration_minutes,
                window.used_percent,
                window.resets_at,
            )
        })
        .collect();
    eprintln!(
        "aswap: candidate={}:{} reason={reason} fetched_at_age_seconds={age:?} windows_minutes_used_percent_resets_at={windows:?}",
        account.provider, account.label,
    );
}

fn rotation_by(
    store: &Store,
    account: &Account,
    launched: Option<&[u8]>,
    deadline: Instant,
) -> bool {
    loop {
        if rotated_since(store, account, launched) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}
fn omit_one_shot(args: &crate::session::AutoArgs, terminal: &mut Option<Terminal>) -> Result<()> {
    // Pass-through re-runs the whole call, input included.
    if terminal.as_ref().is_some_and(Terminal::is_passthrough) {
        return Ok(());
    }
    if args.one_shot || !std::io::stdin().is_terminal() {
        writeln!(std::io::stderr(), "aswap: automatic restart omitted one-shot initial input/print mode; piped stdin is not replayed").safe("cannot report automatic restart")?;
        if let Some(terminal) = terminal {
            terminal.discard_piped_input();
        }
    }
    Ok(())
}
fn quota_fallback(
    account: &Account,
    entries: &[(Account, usage::Cached)],
    settings: &store::Auto,
    at: u64,
    pinned: Option<&str>,
) -> Option<(f64, f64)> {
    if !settings.allows(&account.label, pinned) {
        return None;
    }
    let used = entries
        .iter()
        .find(|(a, _)| a.provider == account.provider && a.label == account.label)?
        .1
        .used(at)?;
    (used >= settings.threshold && used < 100.0).then_some((used, settings.threshold))
}

fn report_quota_fallback(account: &Account, fallback: Option<(f64, f64)>) {
    if let Some((used, threshold)) = fallback {
        // agy readings are judged by the session model's family.
        let what = if account.provider == Provider::Agy {
            "of the session model family's quota used"
        } else {
            "used"
        };
        eprintln!(
            "aswap: last-resort quota fallback to {}:{} ({used:.0}% {what}, soft threshold {threshold:.0}%); using remaining quota instead of waiting for reset",
            account.provider, account.label
        );
    }
}

/// A limited provider can resume on its own account once that account's
/// rejection lapses. Other targets retain the usual forced-switch ranking
/// and below-100% fallback. `Cached::used` requires fresh coverage of every
/// known exhausted window, including in the caches reloaded at commit.
fn recovery_target<'a>(
    current: &str,
    entries: &'a [(Account, usage::Cached)],
    settings: &store::Auto,
    at: u64,
    pinned: Option<&str>,
) -> Option<&'a Account> {
    let usable = |label| {
        entries.iter().find_map(|(account, cache)| {
            (account.label == label
                && settings.allows(&account.label, pinned)
                && cache.used(at).is_some_and(|used| used < 100.0))
            .then_some(account)
        })
    };
    pinned
        .and_then(usable)
        .or_else(|| usage::choose(current, entries, settings, at, true, pinned))
        .or_else(|| usable(current))
        .or_else(|| untested_agy(current, entries, settings, at, pinned))
}

/// The account an `--auto` launch starts on, from cached readings only (no
/// quota read at launch). None keeps `current`.
///
/// agy moves only off a default over the threshold or exhausted, never for
/// a sooner weekly reset alone. A default known to be out without a usable
/// reading ([`agy_out`]) counts as exhausted: then, as in recovery, the
/// session may start on an untested account when none with a known reading
/// has room. With the run's family unknown, every bucket judges the
/// default; if it still has room in one family, it moves only to an
/// account with verified fresh room.
fn launch_choice<'a>(
    provider: Provider,
    current: &str,
    entries: &'a [(Account, usage::Cached)],
    settings: &store::Auto,
    at: u64,
    pinned: Option<&str>,
    family: Option<crate::agy::Family>,
) -> Option<&'a Account> {
    let best = usage::choose(current, entries, settings, at, false, pinned).or_else(|| {
        (pinned.is_none() && provider != Provider::Agy)
            .then(|| usage::prefer_at_launch(current, entries, settings, at))
            .flatten()
    });
    if best.is_some() || provider != Provider::Agy || pinned.is_some() {
        return best;
    }
    let (_, cache) = entries.iter().find(|(a, _)| a.label == current)?;
    if !agy_out(cache, at) {
        return None;
    }
    usage::choose(current, entries, settings, at, true, pinned).or_else(|| {
        // The run's family unknown (no --model, no resumed conversation)
        // and the default has room in one family it has a reading of: the
        // run may well use that family, so it moves only to verified fresh
        // room, never to an account of unknown quota (which may not run).
        let partly = family.is_none()
            && [crate::agy::Family::Gemini, crate::agy::Family::ThirdParty]
                .into_iter()
                .any(|f| agy_room_in(cache, f, settings, at));
        (!partly)
            .then(|| untested_agy(current, entries, settings, at, pinned))
            .flatten()
    })
}

/// Whether an agy reading shows room in family `f`: it has a bucket of
/// that family, and that family alone is not out, not over the threshold
/// and has no unverified limit.
fn agy_room_in(
    cache: &usage::Cached,
    f: crate::agy::Family,
    settings: &store::Auto,
    at: u64,
) -> bool {
    let mut mine = cache.clone();
    crate::agy::for_family(&mut mine, f);
    mine.usage
        .windows
        .iter()
        .any(|w| crate::agy::bucket_family(&w.name) == Some(f))
        && mine.unverified_limits.is_empty()
        && !agy_out(&mine, at)
        && mine.used(at).is_none_or(|used| used < settings.threshold)
}

/// Whether an agy account is known to be out, with or without a usable
/// reading: its reading shows it spent; or, unread now (aged, or its access
/// token aged out), its last reading showed a bucket spent until a reset
/// still ahead; or its own session's limit notice marked it and its next
/// read isn't due; or its login can't be renewed (revoked, or no refresh
/// token).
fn agy_out(cache: &usage::Cached, at: u64) -> bool {
    if cache.error.as_deref().is_some_and(|e| {
        matches!(
            e,
            "agy-refresh-invalid-grant" | "agy-usage-access-expired" | "agy-usage-auth-unavailable"
        )
    }) {
        return true;
    }
    // Its own session's limit notice marked it, and its next read isn't
    // due yet.
    if cache.error.as_deref() == Some("provider-limit") && cache.next_poll_at > at {
        return true;
    }
    match cache.used(at) {
        Some(used) => used >= 100.0,
        None => agy_last_known(cache, at) >= 100.0,
    }
}

/// An agy account's highest bucket use in its last reading, among buckets
/// whose window hasn't reset since.
fn agy_last_known(cache: &usage::Cached, at: u64) -> f64 {
    cache
        .usage
        .windows
        .iter()
        .filter(|w| w.resets_at.is_none_or(|reset| reset > at))
        .map(|w| w.used_percent)
        .fold(0.0_f64, f64::max)
}

/// agy renews its own login only while it runs, so an account no session
/// ran for an hour holds an expired access token and its quota can't be read
/// (`agy-usage-access-stale`), or its reading has simply aged. Rather than
/// leave a session stuck at its limit, an agy session may move to such an
/// account when none with known room is left, provided its last reading
/// shows no bucket exhausted until a reset still ahead and it was not
/// itself found at its limit. If it is out as well, its own notice rejects
/// it for the run, so the search is bounded by the pool.
fn untested_agy<'a>(
    current: &str,
    entries: &'a [(Account, usage::Cached)],
    settings: &store::Auto,
    at: u64,
    pinned: Option<&str>,
) -> Option<&'a Account> {
    let last_known = |cache: &usage::Cached| agy_last_known(cache, at);
    entries
        .iter()
        .filter(|(a, cache)| {
            a.provider == Provider::Agy
                && a.label != current
                && settings.allows(&a.label, pinned)
                && cache.used(at).is_none()
                && cache.error.as_deref().is_none_or(|error| {
                    matches!(error, "agy-usage-access-stale" | "agy-refresh-unavailable")
                })
                && cache.unverified_limits.is_empty()
                && last_known(cache) < 100.0
        })
        .min_by(|(a, x), (b, y)| {
            last_known(x)
                .total_cmp(&last_known(y))
                .then_with(|| a.label.cmp(&b.label))
        })
        .map(|(a, _)| a)
}

/// The one stale agy account a recovery pass may renew: the untested
/// candidate `untested_agy` would rank first among those whose login is
/// stale (or whose last renewal failed for now) and `may_renew` allows.
fn renewal_candidate<'a>(
    current: &str,
    entries: &'a [(Account, usage::Cached)],
    settings: &store::Auto,
    at: u64,
    pinned: Option<&str>,
    may_renew: impl Fn(&Account) -> bool,
) -> Option<&'a Account> {
    let renewable =
        entries
            .iter()
            .filter(|(a, cache)| {
                cache.error.as_deref().is_some_and(|e| {
                    matches!(e, "agy-usage-access-stale" | "agy-refresh-unavailable")
                }) && may_renew(a)
            })
            .cloned()
            .collect::<Vec<_>>();
    let best = untested_agy(current, &renewable, settings, at, pinned)?;
    let label = best.label.clone();
    entries.iter().map(|(a, _)| a).find(|a| a.label == label)
}
/// How long a recovery pass waits for its one renewal and the quota read
/// after it; a slower one finishes in the background and its reading
/// serves the next pass.
const RENEWAL_BUDGET: Duration = Duration::from_secs(15);
/// agy: renew the best stale candidate of this pass, if any (one per pass,
/// within RENEWAL_BUDGET), and use its fresh reading. The others stay
/// untested (last resort) until a later pass or a status renews them.
fn renew_one_agy(
    store: &Store,
    models: &mut crate::models::Gate,
    current: &str,
    settings: &store::Auto,
    pinned: Option<&str>,
    mut entries: Vec<(Account, usage::Cached)>,
) -> Vec<(Account, usage::Cached)> {
    let at = now();
    let Some(account) = renewal_candidate(current, &entries, settings, at, pinned, |a| {
        crate::agy::renewal_may_ask(store, a, at)
    })
    .cloned() else {
        return entries;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let (store, account) = (store.clone(), account.clone());
        std::thread::spawn(move || {
            let _ = tx.send(usage::cached_force(&store, &account, true));
        });
    }
    let Ok(Ok(fresh)) = rx.recv_timeout(RENEWAL_BUDGET) else {
        return entries;
    };
    let fresh = models.filter(store, current, vec![(account.clone(), fresh)]);
    if let (Some(slot), Some((_, cache))) = (
        entries.iter_mut().find(|(a, _)| a.label == account.label),
        fresh.into_iter().next(),
    ) {
        slot.1 = cache;
    }
    entries
}

/// Pure wall-clock schedule, also used with synthetic time in tests. Shared
/// quota caching serializes provider requests; per-supervisor jitter spreads
/// the cache reads and resumed CLI launches after a common reset.
struct Wake {
    next: u64,
    stagger: u64,
    reported: Option<u64>,
}
impl Wake {
    fn new(seed: u64) -> Self {
        Self {
            next: 0,
            stagger: 1 + seed % 30,
            reported: None,
        }
    }
    fn due(&self, at: u64) -> bool {
        at >= self.next
    }
    fn schedule(&mut self, entries: &[(Account, usage::Cached)], hold: Option<u64>, at: u64) {
        let next = entries
            .iter()
            .flat_map(|(_, cache)| {
                cache
                    .reset_times()
                    .chain(std::iter::once(cache.next_poll_at))
            })
            .chain(hold)
            .filter(|when| *when > at)
            .min()
            .unwrap_or(at.saturating_add(300))
            .min(at.saturating_add(300));
        self.next = next.saturating_add(self.stagger);
    }
    fn retry(&mut self, at: u64) {
        self.next = at.saturating_add(6 + self.stagger % 5);
    }
    /// Check now: the Codex reset log changed (a reset may have been
    /// redeemed), so waiting for the next scheduled check would only delay
    /// the resume.
    /// `log`: the reset log's stamp as last seen (None before the first look).
    fn poke(
        &mut self,
        log: &mut Option<Option<crate::shared::Stamp>>,
        store: &Store,
        provider: Provider,
    ) {
        if provider != Provider::Codex {
            return;
        }
        // The journal changes with every reset event, before the snapshot.
        let now_stamp = crate::shared::stamp(&crate::reset::journal_path(store));
        if log.as_ref().is_some_and(|seen| *seen != now_stamp) {
            self.next = 0;
        }
        *log = Some(now_stamp);
    }
    fn report(&mut self, provider: Provider, current: &str, at: u64) {
        if self.reported != Some(self.next) {
            eprintln!(
                "aswap: {provider}:{current} is waiting on a usage limit; watching all accounts, next quota/reset check in {}s",
                self.next.saturating_sub(at)
            );
            self.reported = Some(self.next);
        }
    }
}

// Run-local rejection survives owner cache replacement and refresh observations.
// Keep identity keys private/in-memory so aliases cannot bounce a session back
// onto credentials that this provider process has already rejected.
// A login or model rejection lasts for the run. A limit rejection lapses (see
// `Lapse`), so one limit, or one misread, can't strand a long session once
// every other account is exhausted too.
#[derive(Default)]
struct Rejected {
    labels: std::collections::BTreeMap<String, Option<Lapse>>,
    identities: std::collections::BTreeMap<String, Option<Lapse>>,
}
/// When a limit rejection lapses: after a hold that doubles with each new
/// limit on the account (15 minutes, then 30, ... up to 4 hours), and only once
/// a reading taken after the rejection is below the auto threshold. A verified
/// window reset permits remaining quota above that soft threshold too. Without
/// a reset, near-full accounts cannot trade a session back and forth on the
/// strength of repeated, misleading quota readings.
#[derive(Clone, Copy)]
struct Lapse {
    at: u64,
    count: u32,
    /// A known window boundary when the account rejected the session. Only a
    /// fresh, successful post-reset observation may release the hold early.
    reset: Option<u64>,
    resumed: bool,
}
const LIMIT_HOLD: u64 = 15 * 60;
const LIMIT_HOLD_MAX: u64 = 4 * 3600;
impl Lapse {
    fn hold(&self) -> u64 {
        (LIMIT_HOLD << self.count.saturating_sub(1).min(8)).min(LIMIT_HOLD_MAX)
    }
    /// `redeemed`: when a usage-limit reset was last redeemed on this
    /// account (crate::reset), which counts like the window resetting.
    fn lapsed(
        &self,
        cache: &usage::Cached,
        threshold: f64,
        at: u64,
        redeemed: Option<u64>,
    ) -> bool {
        // A reading taken after the redemption is fresh enough even within
        // the second the account was rejected in. The redemption is stamped
        // when its request returned, and only a reading from a later second
        // counts: one from that same second may predate the spend.
        let redeemed = redeemed.is_some_and(|when| when >= self.at && cache.fetched_at > when);
        let reset = redeemed
            || self
                .reset
                .is_some_and(|reset| at >= reset && cache.fetched_at >= reset);
        (at >= self.at.saturating_add(self.hold()) || reset)
            && (cache.fetched_at > self.at || redeemed)
            // A Codex that reports the backend's permission must grant it:
            // percentages alone never prove recovery there.
            && cache.usage.ordinary_usage.permits_recovery()
            && cache
                .used(at)
                .is_some_and(|used| used < if reset { 100.0 } else { threshold })
    }
    /// The same limit seen again while held stays one rejection; a limit
    /// after the rejection lapsed is a new one, held twice as long.
    fn again(previous: Option<Self>, at: u64) -> Self {
        match previous {
            Some(p) if !p.resumed && at < p.at.saturating_add(p.hold()) => p,
            Some(p) => Self {
                at,
                count: p.count.saturating_add(1),
                reset: None,
                resumed: false,
            },
            None => Self {
                at,
                count: 1,
                reset: None,
                resumed: false,
            },
        }
    }
}
impl Rejected {
    /// Consuming a verified reset is one recovery. If this new provider hits
    /// a limit too, begin a new, doubled hold even before the old hold ends.
    fn resumed(&mut self, store: &Store, account: &Account, accounts: &[Account]) {
        for label in std::iter::once(account.label.clone())
            .chain(crate::identity::duplicates(store, account, accounts))
        {
            if let Some(Some(lapse)) = self.labels.get_mut(&label) {
                lapse.resumed = true;
            }
        }
        if let Some(key) = Self::key(store, account)
            && let Some(Some(lapse)) = self.identities.get_mut(&key)
        {
            lapse.resumed = true;
        }
    }
    /// Reject `account` (and its aliases and identity) for the run, or, for
    /// a `limit`, until the rejection lapses.
    fn reject(&mut self, store: &Store, account: &Account, limit: bool) -> Result<()> {
        let at = now();
        let mut keys = vec![account.label.clone()];
        let (identity, reset) = {
            let _lock = store.lock()?;
            keys.extend(crate::identity::duplicates(
                store,
                account,
                &store.load()?.accounts,
            ));
            let path = store
                .profile(account.provider, &account.label)?
                .join("usage-cache.json");
            let cache: usage::Cached = if path.exists() {
                store::json_read(&path)?
            } else {
                usage::Cached::default()
            };
            (
                Self::key(store, account),
                cache.reset_times().filter(|reset| *reset > at).min(),
            )
        };
        let mark = |map: &mut std::collections::BTreeMap<String, Option<Lapse>>, key: String| {
            let next = match map.get(&key) {
                // A login or model rejection is never weakened by a limit.
                Some(None) => None,
                _ if !limit => None,
                previous => {
                    let mut lapse = Lapse::again(previous.copied().flatten(), at);
                    if lapse.at == at {
                        lapse.reset = reset;
                    }
                    Some(lapse)
                }
            };
            map.insert(key, next);
        };
        for key in keys {
            mark(&mut self.labels, key);
        }
        if let Some(key) = identity {
            mark(&mut self.identities, key);
        }
        Ok(())
    }
    fn key(store: &Store, account: &Account) -> Option<String> {
        crate::identity::read(
            account.provider,
            &store.profile(account.provider, &account.label).ok()?,
        )
        .ok()?
        .lock_key()
    }
    fn filter(
        &self,
        store: &Store,
        current: &str,
        threshold: f64,
        entries: Vec<(Account, usage::Cached)>,
    ) -> Vec<(Account, usage::Cached)> {
        self.filter_at(store, current, threshold, entries, now())
    }
    fn next_lapse(&self, at: u64) -> Option<u64> {
        self.labels
            .values()
            .chain(self.identities.values())
            .flatten()
            .map(|lapse| lapse.at.saturating_add(lapse.hold()))
            .filter(|when| *when > at)
            .min()
    }
    fn filter_at(
        &self,
        store: &Store,
        current: &str,
        threshold: f64,
        entries: Vec<(Account, usage::Cached)>,
        at: u64,
    ) -> Vec<(Account, usage::Cached)> {
        let redeemed = if entries.iter().any(|(a, _)| a.provider == Provider::Codex) {
            crate::reset::redeemed(store)
        } else {
            Default::default()
        };
        let held =
            |rejection: Option<&Option<Lapse>>, cache: &usage::Cached, label: &str| match rejection
            {
                None => false,
                Some(None) => true,
                Some(Some(lapse)) => {
                    !lapse.lapsed(cache, threshold, at, redeemed.get(label).copied())
                }
            };
        entries
            .into_iter()
            .filter_map(|(a, mut cache)| {
                let rejected = held(self.labels.get(&a.label), &cache, &a.label)
                    || Self::key(store, &a)
                        .is_some_and(|key| held(self.identities.get(&key), &cache, &a.label));
                if rejected && trace_selection_enabled() {
                    eprintln!(
                        "aswap: candidate={}:{} reason=run-rejected",
                        a.provider, a.label
                    );
                }
                if a.label == current {
                    // choose() needs the current entry even while rejected,
                    // but same-account recovery must respect its hold too.
                    if rejected {
                        cache.error = Some("run-rejected".into());
                    }
                    Some((a, cache))
                } else {
                    (!rejected).then_some((a, cache))
                }
            })
            .collect()
    }
}
/// Automatic restarts are bounded per hour rather than per run, so a session
/// that lives for days can still switch when its accounts reset, while a run
/// misled by its observations stops after eight quick restarts.
#[derive(Default)]
struct Restarts(std::collections::VecDeque<Instant>);
const RESTARTS: usize = 8;
const RESTART_WINDOW: Duration = Duration::from_secs(3600);
impl Restarts {
    fn capped(&mut self) -> bool {
        while self
            .0
            .front()
            .is_some_and(|at| at.elapsed() >= RESTART_WINDOW)
        {
            self.0.pop_front();
        }
        self.0.len() >= RESTARTS
    }
    fn record(&mut self) {
        self.0.push_back(Instant::now());
    }
}

/// How long after `presence/<id>.lock` appears to let agy finish redrawing its
/// resumed conversation before injecting the switch resume prompt over the PTY.
const AGY_PROMPT_SETTLE: Duration = Duration::from_millis(750);
/// Give up injecting the switch resume prompt if agy never locks the expected
/// conversation (e.g. failed startup or user closed it).
const AGY_PROMPT_TIMEOUT: Duration = Duration::from_secs(30);

struct PreparedResume {
    args: Vec<String>,
    /// For `agy`, `(conversation_id, resume_prompt)` to inject over the PTY
    /// once `presence/<id>.lock` proves the conversation loaded.
    agy_prompt: Option<(String, String)>,
}

struct PendingAgyPrompt {
    id: String,
    prompt: String,
    armed_at: Instant,
    presence_seen: Option<Instant>,
}

impl PendingAgyPrompt {
    fn new(id: String, prompt: String) -> Self {
        Self {
            id,
            prompt,
            armed_at: Instant::now(),
            presence_seen: None,
        }
    }
}

fn prepare_live_resume(
    store: &Store,
    provider: Provider,
    args: &crate::session::AutoArgs,
    tracker: &mut crate::session::Tracker,
    pid: u32,
) -> Result<PreparedResume> {
    if matches!(provider, Provider::Codex | Provider::Agy) {
        tracker.observe_now(pid)?;
    }
    prepare_resume(store, provider, args, tracker)
}

// Build the exact argv before stopping a live provider. Unknown identity or
// ambiguous option arity must leave the current conversation available.
fn prepare_resume(
    store: &Store,
    provider: Provider,
    args: &crate::session::AutoArgs,
    tracker: &crate::session::Tracker,
) -> Result<PreparedResume> {
    let prompt = {
        let _lock = store.lock()?;
        store
            .load()?
            .auto
            .get(&provider)
            .cloned()
            .unwrap_or_default()
            .resume_prompt
    };
    let id = tracker.id()?.to_owned();
    let argv = args.resume(provider, &id, prompt.as_deref())?;
    let agy_prompt = if provider == Provider::Agy {
        prompt.filter(|p| !p.is_empty()).map(|p| (id, p))
    } else {
        None
    };
    Ok(PreparedResume {
        args: argv,
        agy_prompt,
    })
}

/// Replace an outdated session/conversation UUID inside a `herdr` `agent.resume`
/// label command string without disturbing surrounding flags or quoting.
/// Returns `Some(updated)` only when an existing different valid UUID was found.
fn rewrite_resume_session(resume: &str, provider: Provider, new_id: &str) -> Option<String> {
    if !crate::session::valid_id(new_id) {
        return None;
    }
    let flags: &[&str] = match provider {
        Provider::Agy => &["--conversation", "--resume", "-r"],
        Provider::Claude => &["--resume", "-r", "--session-id"],
        Provider::Codex => &["resume"],
    };
    let bytes = resume.as_bytes();
    for flag in flags {
        let mut search = 0;
        while let Some(rel) = resume[search..].find(flag) {
            let start = search + rel;
            let after_flag = start + flag.len();
            let boundary_before = start == 0 || bytes[start - 1].is_ascii_whitespace();
            if boundary_before && after_flag < bytes.len() {
                let sep = bytes[after_flag];
                if sep == b'=' || sep.is_ascii_whitespace() {
                    let mut val_start = after_flag + 1;
                    if sep.is_ascii_whitespace() {
                        while val_start < bytes.len() && bytes[val_start].is_ascii_whitespace() {
                            val_start += 1;
                        }
                    }
                    let mut val_end = val_start;
                    while val_end < bytes.len()
                        && !bytes[val_end].is_ascii_whitespace()
                        && !matches!(bytes[val_end], b'\'' | b'"')
                    {
                        val_end += 1;
                    }
                    let existing = &resume[val_start..val_end];
                    if crate::session::valid_id(existing) {
                        if existing.eq_ignore_ascii_case(new_id) {
                            return None;
                        }
                        let mut out = String::with_capacity(resume.len());
                        out.push_str(&resume[..val_start]);
                        out.push_str(new_id);
                        out.push_str(&resume[val_end..]);
                        return Some(out);
                    }
                }
            }
            search = after_flag;
        }
    }
    None
}

/// Best-effort background sync of `herdr-core` `agent.session` (and
/// `agent.resume` when present) for the terminal directly owning this `aswap`
/// supervisor. Runs off the PTY thread and verifies terminal ownership via
/// `hc get <id> --json` so nested subshells/subagents can never hijack labels.
fn sync_herdr_session(term_id: String, supervisor_pid: u32, provider: Provider, live_id: String) {
    std::thread::spawn(move || {
        let Ok(out) = std::process::Command::new("hc")
            .args(["get", &term_id, "--json"])
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let Ok(info) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
            return;
        };
        let pid_u64 = u64::from(supervisor_pid);
        let owns_terminal = info.get("pid").and_then(serde_json::Value::as_u64) == Some(pid_u64)
            || info
                .pointer("/foreground/pid")
                .and_then(serde_json::Value::as_u64)
                == Some(pid_u64);
        if !owns_terminal {
            return;
        }
        let labels = info.get("labels");
        let current_session = labels
            .and_then(|l| l.get("agent.session"))
            .and_then(serde_json::Value::as_str);
        let needs_session = current_session != Some(live_id.as_str());
        let new_resume = labels
            .and_then(|l| l.get("agent.resume"))
            .and_then(serde_json::Value::as_str)
            .and_then(|r| rewrite_resume_session(r, provider, &live_id));
        if !needs_session && new_resume.is_none() {
            return;
        }
        let mut cmd = std::process::Command::new("hc");
        cmd.args(["label", &term_id, &format!("agent.session={live_id}")]);
        if let Some(resume) = new_resume {
            cmd.arg(format!("agent.resume={resume}"));
        }
        let _ = cmd.output();
    });
}

/// Poll the refresh owner on a helper thread; true unless the poll failed
/// (an exchange that is not due yet still counts, as the old inline poll did).
/// Followers only: without a configured owner there is nothing to do.
fn background_poll(store: &Store) -> Option<std::thread::JoinHandle<bool>> {
    if !crate::coordination::follower(store).unwrap_or(false) {
        return None;
    }
    let store = store.clone();
    Some(std::thread::spawn(move || {
        crate::coordination::poll(&store, None, false).is_ok()
    }))
}
/// A follower's poll that skips the 30s schedule: after a login error the
/// owner may hold a rotated token this follower has not received yet.
fn immediate_poll(store: &Store) -> Option<std::thread::JoinHandle<bool>> {
    let store = store.clone();
    Some(std::thread::spawn(move || {
        crate::coordination::poll(&store, None, true).is_ok()
    }))
}
pub fn observations(
    store: &Store,
    provider: Provider,
) -> Result<(Vec<(Account, usage::Cached)>, store::Auto)> {
    // On a follower, poll once and read every profile's usage cache under a
    // single store lock instead of taking store.lock() and polling per profile
    // (cuts flock contention by ~9x during multi-session recovery storms).
    if provider != Provider::Agy && crate::coordination::follower(store)? {
        let sync_ok = crate::coordination::poll(store, None, false).is_ok();
        let _lock = store.lock()?;
        let state = store.load()?;
        let settings = state.auto.get(&provider).cloned().unwrap_or_default();
        let at = now();
        let entries = state
            .accounts
            .into_iter()
            .filter(|a| a.provider == provider)
            .map(|a| {
                let path = store.profile(provider, &a.label)?.join("usage-cache.json");
                let mut cache = if path.exists() {
                    store::json_read(&path)?
                } else {
                    usage::Cached::default()
                };
                if !sync_ok && !cache.is_auth_expired() {
                    cache.error = Some("sync-unavailable".into());
                    cache.http_status = None;
                }
                let cache = usage::judged(cache, usage::local_login(store, &a, at), false);
                Ok((a, cache))
            })
            .collect::<Result<Vec<_>>>()?;
        return Ok((entries, settings));
    }
    let (accounts, settings) = {
        let _lock = store.lock()?;
        let state = store.load()?;
        (
            state
                .accounts
                .into_iter()
                .filter(|a| a.provider == provider)
                .collect::<Vec<_>>(),
            state.auto.get(&provider).cloned().unwrap_or_default(),
        )
    };
    // agy: no renewal here; a recovery pass renews one account itself
    // (renew_one_agy), so a pass never waits on every stale login in turn.
    let entries = accounts
        .into_iter()
        .map(|a| {
            if a.provider == Provider::Agy {
                usage::cached_passive(store, &a).map(|c| crate::agy::judged(store, &a, c, now()))
            } else {
                usage::cached(store, &a)
            }
            .map(|cache| (a, cache))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((entries, settings))
}
/// Auto changes the launcher's active account. Existing isolated runs retain
/// their profile; explicit --activate-live swaps the default Claude login.
pub fn tick(store: &Store, provider: Provider, activate_live: bool) -> Result<Option<String>> {
    if provider == Provider::Agy {
        return Ok(None);
    }
    {
        let _lock = store.lock()?;
        if !store.load()?.auto.get(&provider).is_some_and(|s| s.enabled) {
            return Ok(None);
        }
    }
    let (entries, _) = observations(store, provider)?;
    let _lock = store.lock()?;
    let mut state = store.load()?;
    let settings = state.auto.get(&provider).cloned().unwrap_or_default();
    if !settings.enabled {
        return Ok(None);
    }
    let Some(current) = state.active.get(&provider) else {
        return Ok(None);
    };
    let at = now();
    let Some(account) = usage::choose(current, &entries, &settings, at, false, None)
        .or_else(|| usage::prefer_at_launch(current, &entries, &settings, at))
    else {
        return Ok(None);
    };
    if activate_live {
        crate::provider::activate_profile(store, account)?;
    }
    state.active.insert(provider, account.label.clone());
    state.auto.entry(provider).or_default().last_switch = now();
    store.save(&state)?;
    Ok(Some(account.label.clone()))
}

/// Pure local check (no network or SSH) for whether the active default account
/// is now unusable (`AuthExpired` or `Exhausted`) and another cached account is
/// eligible, so `aswap auto watch` can wake immediately instead of sleeping for
/// the full poll interval.
pub fn active_needs_failover(store: &Store, provider: Provider, at: u64) -> bool {
    if provider == Provider::Agy {
        return false;
    }
    let Ok(_lock) = store.lock() else {
        return false;
    };
    let Ok(state) = store.load() else {
        return false;
    };
    let settings = state.auto.get(&provider).cloned().unwrap_or_default();
    if !settings.enabled {
        return false;
    }
    let Some(current) = state.active.get(&provider) else {
        return false;
    };
    let Ok(entries) = entries_from_cache_at(store, provider, at) else {
        return false;
    };
    let Some((_, current_cache)) = entries.iter().find(|(a, _)| a.label == *current) else {
        return false;
    };
    current_cache.is_exhausted_or_unusable(at)
        && usage::choose(current, &entries, &settings, at, false, None).is_some()
}

fn entries_from_cache(store: &Store, provider: Provider) -> Result<Vec<(Account, usage::Cached)>> {
    entries_from_cache_at(store, provider, now())
}

fn entries_from_cache_at(
    store: &Store,
    provider: Provider,
    at: u64,
) -> Result<Vec<(Account, usage::Cached)>> {
    store
        .load()?
        .accounts
        .into_iter()
        .filter(|a| a.provider == provider)
        .map(|a| {
            let path = store.profile(provider, &a.label)?.join("usage-cache.json");
            let cache = if path.exists() {
                store::json_read(&path)?
            } else {
                usage::Cached::default()
            };
            let cache = usage::judged(cache, usage::local_login(store, &a, at), false);
            let cache = crate::agy::judged(store, &a, cache, at);
            Ok((a, cache))
        })
        .collect()
}

#[cfg(test)]
mod rejection_tests {
    use super::*;

    fn cache(used: f64, fetched_at: u64) -> usage::Cached {
        usage::Cached {
            usage: usage::Usage {
                windows: vec![usage::Window {
                    name: "seven_day".into(),
                    used_percent: used,
                    resets_at: None,
                    duration_minutes: Some(10080),
                    codex_slot: None,
                }],
                ..Default::default()
            },
            fetched_at,
            ..Default::default()
        }
    }

    #[test]
    fn a_limit_rejection_lapses_after_its_hold_on_a_fresh_reading_below_threshold() {
        let lapse = Lapse {
            at: 10_000,
            count: 1,
            reset: None,
            resumed: false,
        };
        let later = 10_000 + LIMIT_HOLD;
        // Held for the hold, however good the reading.
        assert!(!lapse.lapsed(&cache(5.0, later - 10), 90.0, later - 1, None));
        assert!(lapse.lapsed(&cache(5.0, later - 10), 90.0, later, None));
        // Only a reading taken after the rejection, below the threshold, and
        // without an error counts.
        assert!(!lapse.lapsed(&cache(5.0, 9_999), 90.0, 10_500 + LIMIT_HOLD, None));
        assert!(!lapse.lapsed(&cache(95.0, later), 90.0, later, None));
        let mut failed = cache(5.0, later);
        failed.error = Some("provider-limit".into());
        assert!(!lapse.lapsed(&failed, 90.0, later, None));
    }

    #[test]
    fn a_new_limit_after_a_lapse_is_held_twice_as_long() {
        let first = Lapse::again(None, 1_000);
        assert_eq!(
            (first.at, first.count, first.hold()),
            (1_000, 1, LIMIT_HOLD)
        );
        // Seen again every tick while held: still the same rejection.
        let same = Lapse::again(Some(first), 1_000 + LIMIT_HOLD - 1);
        assert_eq!((same.at, same.count), (1_000, 1));
        let second = Lapse::again(Some(first), 1_000 + LIMIT_HOLD);
        assert_eq!((second.count, second.hold()), (2, 2 * LIMIT_HOLD));
        let many = Lapse {
            at: 0,
            count: 30,
            reset: None,
            resumed: false,
        };
        assert_eq!(many.hold(), LIMIT_HOLD_MAX);
    }

    #[test]
    fn a_new_limit_after_an_early_reset_starts_a_new_doubled_hold() {
        let first = Lapse {
            at: 1_000,
            count: 1,
            reset: Some(1_030),
            resumed: true,
        };
        let next = Lapse::again(Some(first), 1_031);
        assert_eq!(
            (next.at, next.count, next.hold()),
            (1_031, 2, 2 * LIMIT_HOLD)
        );
        assert_eq!(next.reset, None);
        assert!(!next.lapsed(&cache(2.0, 1_032), 90.0, 1_032, None));
        // A reset redeemed after the rejection, with a fresh reading after it,
        // releases the hold at once (below 100%, like a window reset).
        assert!(next.lapsed(&cache(95.0, 1_040), 90.0, 1_041, Some(1_035)));
        assert!(
            !next.lapsed(&cache(95.0, 1_034), 90.0, 1_041, Some(1_035)),
            "reading predates it"
        );
        assert!(
            !next.lapsed(&cache(95.0, 1_035), 90.0, 1_041, Some(1_035)),
            "a reading from the redemption's own second may predate it"
        );
        assert!(next.lapsed(&cache(95.0, 1_036), 90.0, 1_041, Some(1_035)));
        assert!(
            !next.lapsed(&cache(95.0, 1_040), 90.0, 1_041, Some(1_030)),
            "redeemed before"
        );
        assert!(
            !next.lapsed(&cache(100.0, 1_040), 90.0, 1_041, Some(1_035)),
            "still full"
        );
        // Audit F6: where Codex reports the backend's permission, only a
        // grant counts as recovery; percentages alone never do.
        for (ordinary, recovers) in [
            (usage::OrdinaryUsage::Allowed, true),
            (usage::OrdinaryUsage::NotReported, true),
            (usage::OrdinaryUsage::Unknown, false),
            (usage::OrdinaryUsage::Denied, false),
        ] {
            let mut reading = cache(5.0, 1_040);
            reading.usage.ordinary_usage = ordinary;
            assert_eq!(
                next.lapsed(&reading, 90.0, 1_041, Some(1_035)),
                recovers,
                "{ordinary:?}"
            );
        }
    }

    #[test]
    fn accounts_near_the_limit_never_trade_a_session_back_and_forth() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path().join("store")).unwrap();
        let account = |label: &str| Account {
            provider: Provider::Claude,
            label: label.into(),
        };
        let at = now();
        let mut rejected = Rejected::default();
        // "a" hit its limit two hours ago (its hold is over); now on "b".
        rejected.labels.insert(
            "a".into(),
            Some(Lapse {
                at: at - 7200,
                count: 1,
                reset: None,
                resumed: false,
            }),
        );
        rejected.labels.insert("expired".into(), None);
        let kept = |entries: Vec<(Account, usage::Cached)>| {
            rejected
                .filter(&store, "b", 90.0, entries)
                .into_iter()
                .map(|(a, _)| a.label)
                .collect::<Vec<_>>()
        };
        // Still near 100%: "a" stays rejected, so "b" can't bounce back to it.
        assert_eq!(
            kept(vec![
                (account("a"), cache(98.0, at)),
                (account("b"), cache(99.0, at))
            ]),
            vec!["b"]
        );
        // "a" reset (or the limit was misread): it is a candidate again.
        assert_eq!(
            kept(vec![
                (account("a"), cache(3.0, at)),
                (account("b"), cache(99.0, at))
            ]),
            vec!["a", "b"]
        );
        // A login rejection never lapses.
        assert_eq!(
            kept(vec![
                (account("expired"), cache(3.0, at)),
                (account("b"), cache(99.0, at))
            ]),
            vec!["b"]
        );
    }

    #[test]
    fn restarts_are_capped_per_hour_not_per_run() {
        let mut restarts = Restarts::default();
        for _ in 0..RESTARTS {
            assert!(!restarts.capped());
            restarts.record();
        }
        assert!(restarts.capped());
        // An hour later the same session may switch again (unless this
        // machine has been up for less than an hour).
        if let Some(old) = Instant::now().checked_sub(RESTART_WINDOW) {
            restarts.0.iter_mut().for_each(|at| *at = old);
            assert!(!restarts.capped());
        }
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;

    const AT: u64 = 10_000;

    fn entry(
        provider: Provider,
        label: &str,
        used: f64,
        reset: Option<u64>,
        at: u64,
    ) -> (Account, usage::Cached) {
        (
            Account {
                provider,
                label: label.into(),
            },
            usage::Cached {
                usage: usage::Usage {
                    windows: vec![usage::Window {
                        name: "weekly".into(),
                        used_percent: used,
                        resets_at: reset,
                        duration_minutes: Some(10080),
                        codex_slot: None,
                    }],
                    ..Default::default()
                },
                fetched_at: at,
                next_poll_at: at + usage::TTL,
                ..Default::default()
            },
        )
    }

    #[test]
    fn every_selection_path_prefers_the_soonest_weekly_reset_for_both_providers() {
        let settings = store::Auto {
            prefer: store::Prefer::WeeklyReset,
            ..Default::default()
        };
        for provider in [Provider::Claude, Provider::Codex] {
            let entries = [
                entry(provider, "current", 100.0, Some(AT + 4 * 86_400), AT),
                entry(provider, "later", 20.0, Some(AT + 5 * 86_400), AT),
                entry(provider, "sooner", 60.0, Some(AT + 86_400), AT),
                entry(provider, "unknown", 5.0, None, AT),
            ];
            let label = |a: Option<&Account>| a.map(|a| a.label.clone());
            // Launch and the monitor tick: a forced switch off an exhausted account.
            assert_eq!(
                label(usage::choose(
                    "current", &entries, &settings, AT, false, None
                )),
                Some("sooner".into()),
                "{provider}"
            );
            // Quota fallback after a provider limit, and supervisor recovery.
            assert_eq!(
                label(usage::choose(
                    "current", &entries, &settings, AT, true, None
                )),
                Some("sooner".into()),
                "{provider}"
            );
            assert_eq!(
                label(recovery_target("current", &entries, &settings, AT, None)),
                Some("sooner".into()),
                "{provider}"
            );
            // Launch preference and the monitor move off a later-resetting account.
            for current in ["later", "unknown"] {
                assert_eq!(
                    label(usage::prefer_at_launch(current, &entries, &settings, AT)),
                    Some("sooner".into()),
                    "{provider} {current}"
                );
            }
            assert!(usage::prefer_at_launch("sooner", &entries, &settings, AT).is_none());
            // Headroom ranks by most room instead.
            let headroom = store::Auto {
                prefer: store::Prefer::Headroom,
                ..Default::default()
            };
            assert_eq!(
                label(recovery_target("current", &entries, &headroom, AT, None)),
                Some("unknown".into())
            );
        }
    }

    #[test]
    fn a_recovery_pass_renews_only_the_best_stale_candidate() {
        let stale = |label: &str, used: f64, error: Option<&str>| {
            let (account, mut cache) = entry(
                Provider::Agy,
                label,
                used,
                Some(AT + 3600),
                AT - 2 * usage::TTL,
            );
            cache.fetched_at = AT - usage::STALE_AFTER - 1;
            cache.error = error.map(str::to_owned);
            (account, cache)
        };
        let entries = [
            entry(Provider::Agy, "current", 100.0, Some(AT + 3600), AT),
            stale("cooling", 5.0, Some("agy-usage-access-stale")),
            stale("aged", 0.0, None),
            stale("revoked", 0.0, Some("agy-refresh-invalid-grant")),
            stale("busy", 60.0, Some("agy-usage-access-stale")),
            stale("best", 30.0, Some("agy-refresh-unavailable")),
            stale("spent", 100.0, Some("agy-usage-access-stale")),
        ];
        let settings = store::Auto::default();
        let may_renew = |a: &Account| a.label != "cooling";
        let chosen = renewal_candidate("current", &entries, &settings, AT, None, may_renew);
        assert_eq!(chosen.map(|a| a.label.as_str()), Some("best"));
        // Nothing renewable: none.
        let none = renewal_candidate("current", &entries[..4], &settings, AT, None, may_renew);
        assert!(none.is_none());
    }

    #[test]
    fn an_agy_launch_moves_off_a_default_known_to_be_out() {
        let settings = store::Auto::default();
        let unread = |label: &str, used: f64, reset: u64, error: Option<&str>| {
            let (account, mut cache) =
                entry(Provider::Agy, label, used, Some(reset), AT - 2 * usage::TTL);
            cache.fetched_at = AT - usage::STALE_AFTER - 1;
            cache.error = error.map(str::to_owned);
            (account, cache)
        };
        let fresh =
            |label: &str, used: f64| entry(Provider::Agy, label, used, Some(AT + 3 * 86_400), AT);
        let ahead = AT + 2 * 86_400;
        let pick = |entries: &[(Account, usage::Cached)]| {
            launch_choice(Provider::Agy, "default", entries, &settings, AT, None, None)
                .map(|a| a.label.clone())
        };
        // A default whose last reading showed its weekly bucket spent, with
        // the reset still ahead, is out even once that reading aged or its
        // access token did (an idle server's usual state).
        for error in [
            None,
            Some("agy-usage-access-stale"),
            Some("agy-refresh-unavailable"),
        ] {
            let entries = [unread("default", 100.0, ahead, error), fresh("room", 10.0)];
            assert_eq!(pick(&entries), Some("room".into()), "{error:?}");
        }
        // A login that can't be renewed (revoked, or no refresh token) is
        // never launched on while another can be.
        for error in [
            "agy-refresh-invalid-grant",
            "agy-usage-access-expired",
            "agy-usage-auth-unavailable",
        ] {
            let entries = [
                unread("default", 10.0, ahead, Some(error)),
                fresh("room", 10.0),
            ];
            assert_eq!(pick(&entries), Some("room".into()), "{error}");
        }
        // Out, and no account with a known reading has room: the best
        // untested one (lowest last-known use), never a revoked or spent one.
        let entries = [
            fresh("default", 100.0),
            unread("spent", 100.0, ahead, Some("agy-usage-access-stale")),
            unread("revoked", 0.0, ahead, Some("agy-refresh-invalid-grant")),
            unread("busy", 60.0, ahead, Some("agy-usage-access-stale")),
            unread("untested", 20.0, ahead, None),
        ];
        assert_eq!(pick(&entries), Some("untested".into()));
        assert_eq!(pick(&entries[..3]), None, "only spent or revoked ones");
        // Stale defaults fail over to a fresh healthy account (AccountHealth::Stale),
        // but stay put when no fresh healthy alternative is available.
        for (used, reset) in [(40.0, ahead), (100.0, AT - 1), (100.0, AT)] {
            let entries = [unread("default", used, reset, None), fresh("room", 10.0)];
            assert_eq!(pick(&entries), Some("room".into()), "{used} {reset}");
            let no_fresh = [
                unread("default", used, reset, None),
                unread("other", 10.0, ahead, None),
            ];
            assert_eq!(pick(&no_fresh), None, "no fresh backup: {used} {reset}");
        }
        // Its own session's limit notice marked it (provider-limit): fails over
        // to a fresh healthy account whether next_poll_at is ahead or due.
        let mut marked = unread("default", 40.0, ahead, Some("provider-limit"));
        marked.1.next_poll_at = AT + 60;
        assert_eq!(
            pick(&[marked.clone(), fresh("room", 10.0)]),
            Some("room".into())
        );
        marked.1.next_poll_at = AT;
        assert_eq!(pick(&[marked, fresh("room", 10.0)]), Some("room".into()));
        // Claude and Codex also fail over from stale caches when a fresh healthy
        // alternative is available (AccountHealth::Stale).
        for provider in [Provider::Claude, Provider::Codex] {
            let (account, mut cache) =
                entry(provider, "default", 100.0, Some(ahead), AT - 2 * usage::TTL);
            cache.fetched_at = AT - usage::STALE_AFTER - 1;
            let entries = [
                (account, cache),
                entry(provider, "room", 10.0, Some(AT + 3 * 86_400), AT),
            ];
            let settings = store::Auto {
                prefer: store::Prefer::Headroom,
                ..Default::default()
            };
            assert_eq!(
                launch_choice(provider, "default", &entries, &settings, AT, None, None)
                    .map(|a| a.label.clone()),
                Some("room".into()),
                "{provider}"
            );
        }
    }

    /// A launch whose model family is unknown (no --model, no resumed
    /// conversation) is judged by every bucket, so a default spent in one
    /// family moves (e971008). But while it has room in the other family,
    /// it moves only to an account with verified fresh room, never to one
    /// of unknown quota that may not even run (an aged or expired login).
    #[test]
    fn an_agy_launch_of_unknown_family_moves_a_partly_spent_default_only_to_fresh_room() {
        let settings = store::Auto::default();
        let ahead = AT + 2 * 86_400;
        let agy = |label: &str, buckets: &[(&str, f64, u64)], fetched: u64| {
            let (account, mut cache) = entry(Provider::Agy, label, 0.0, None, fetched);
            cache.usage.windows = buckets
                .iter()
                .map(|&(name, used, reset)| usage::Window {
                    name: name.into(),
                    used_percent: used,
                    resets_at: Some(reset),
                    duration_minutes: Some(if name.ends_with("5h") { 300 } else { 10080 }),
                    codex_slot: None,
                })
                .collect();
            (account, cache)
        };
        let both = |label: &str, used: f64, fetched: u64| {
            agy(
                label,
                &[("gemini-weekly", used, ahead), ("3p-weekly", used, ahead)],
                fetched,
            )
        };
        let room = both("room", 10.0, AT);
        let mut untested = both("untested", 10.0, AT - usage::STALE_AFTER - 1);
        untested.1.error = Some("agy-usage-access-stale".into());
        let pick = |entries: &[(Account, usage::Cached)], family| {
            launch_choice(
                Provider::Agy,
                "default",
                entries,
                &settings,
                AT,
                None,
                family,
            )
            .map(|a| a.label.clone())
        };
        // Gemini room, 3p spent (incident shape), fresh or aged with the
        // Gemini 5h window reset since.
        let split = agy(
            "default",
            &[("gemini-weekly", 40.0, ahead), ("3p-weekly", 100.0, ahead)],
            AT,
        );
        let aged = agy(
            "default",
            &[
                ("gemini-5h", 28.0, AT - 60),
                ("gemini-weekly", 73.0, ahead),
                ("3p-weekly", 100.0, ahead),
            ],
            AT - usage::STALE_AFTER - 1,
        );
        for default in [split, aged] {
            // Verified fresh room elsewhere: moves there.
            assert_eq!(
                pick(&[default.clone(), room.clone(), untested.clone()], None),
                Some("room".into())
            );
            // Only an account of unknown quota: stays (the run's own notice
            // decides), never lands on it.
            assert_eq!(pick(&[default.clone(), untested.clone()], None), None);
            // A third-party run on it is plainly out: the untested account
            // is its last resort, as before.
            let mut third = default.clone();
            crate::agy::for_family(&mut third.1, crate::agy::Family::ThirdParty);
            let mut other = untested.clone();
            crate::agy::for_family(&mut other.1, crate::agy::Family::ThirdParty);
            assert_eq!(
                pick(&[third, other], Some(crate::agy::Family::ThirdParty)),
                Some("untested".into())
            );
        }
        // Spent in every family it has a reading of: the untested account
        // is the last resort, as before.
        let spent = both("default", 100.0, AT);
        assert_eq!(
            pick(&[spent, untested.clone()], None),
            Some("untested".into())
        );
    }

    /// An agy login with no refresh token whose access token has aged out
    /// can't run: launch and recovery read it as expired, so it is never
    /// tried as an untested account.
    #[test]
    fn an_aged_agy_login_without_a_refresh_token_reads_as_expired() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let mut state = store.load().unwrap();
        for label in ["norefresh", "renewable", "valid"] {
            state.accounts.push(Account {
                provider: Provider::Agy,
                label: label.into(),
            });
        }
        store.save(&state).unwrap();
        // A login with no refresh token whose access token is still good
        // isn't expired (yet).
        for (label, refresh, expiry) in [
            ("norefresh", "", "2020-01-01T00:00:00Z"),
            ("renewable", "synthetic-r", "2020-01-01T00:00:00Z"),
            ("valid", "", "2099-01-01T00:00:00Z"),
        ] {
            let profile = store.profile(Provider::Agy, label).unwrap();
            store::json_write(
                &profile.join(Provider::Agy.auth_file()),
                &serde_json::json!({"auth_method":"consumer","id_token_email":"one@example.com",
                    "token":{"access_token":"synthetic-a","refresh_token":refresh,
                    "expiry":expiry}}),
            )
            .unwrap();
            let (_, cache) = entry(Provider::Agy, label, 20.0, Some(now() + 3600), now() - 4000);
            store::json_write(&profile.join("usage-cache.json"), &cache).unwrap();
        }
        let entries = entries_from_cache(&store, Provider::Agy).unwrap();
        let error = |label: &str| {
            entries
                .iter()
                .find(|(a, _)| a.label == label)
                .and_then(|(_, c)| c.error.clone())
        };
        assert_eq!(
            error("norefresh").as_deref(),
            Some("agy-usage-access-expired")
        );
        assert_eq!(error("renewable"), None);
        assert_eq!(error("valid"), None);
        let settings = store::Auto::default();
        let picked = untested_agy("current", &entries, &settings, now(), None);
        assert_eq!(picked.map(|a| a.label.as_str()), Some("renewable"));
    }

    #[test]
    fn agy_recovery_tries_an_unread_account_only_when_none_has_known_room() {
        let stale = |label: &str, used: f64, error: Option<&str>| {
            let (account, mut cache) = entry(
                Provider::Agy,
                label,
                used,
                Some(AT + 3600),
                AT - 2 * usage::TTL,
            );
            cache.fetched_at = AT - usage::STALE_AFTER - 1;
            cache.error = error.map(str::to_owned);
            (account, cache)
        };
        let settings = store::Auto::default();
        let label = |a: Option<&Account>| a.map(|a| a.label.clone());
        let current = entry(Provider::Agy, "current", 100.0, Some(AT + 3600), AT);
        // A known account with room wins over an unread one.
        let entries = [
            current.clone(),
            stale("unread", 0.0, Some("agy-usage-access-stale")),
            entry(Provider::Agy, "room", 40.0, Some(AT + 3600), AT),
        ];
        assert_eq!(
            label(recovery_target("current", &entries, &settings, AT, None)),
            Some("room".into())
        );
        // None with known room: the unread one with the most last-known
        // room, never one last seen out (until a reset still ahead), found
        // at its limit, or whose login cannot renew.
        let entries = [
            current.clone(),
            stale("aged", 60.0, None),
            stale("unread", 20.0, Some("agy-usage-access-stale")),
            stale("out", 100.0, None),
            stale("limited", 0.0, Some("provider-limit")),
            stale("expired", 0.0, Some("agy-usage-access-expired")),
        ];
        assert_eq!(
            label(recovery_target("current", &entries, &settings, AT, None)),
            Some("unread".into())
        );
        // A renewal that failed for now (network, 5xx) leaves the account
        // as untested as a stale one; a revoked login never qualifies.
        let entries = [
            current.clone(),
            stale("revoked", 0.0, Some("agy-refresh-invalid-grant")),
            stale("unrenewed", 30.0, Some("agy-refresh-unavailable")),
        ];
        assert_eq!(
            label(recovery_target("current", &entries, &settings, AT, None)),
            Some("unrenewed".into())
        );
        let mut reset = stale("reset", 100.0, None);
        reset.1.usage.windows[0].resets_at = Some(AT - 1);
        assert_eq!(
            label(recovery_target(
                "current",
                &[current.clone(), reset],
                &settings,
                AT,
                None
            )),
            Some("reset".into())
        );
        for left in [
            stale("out", 100.0, None),
            stale("limited", 0.0, Some("provider-limit")),
            stale("expired", 0.0, Some("agy-usage-access-expired")),
        ] {
            assert!(
                recovery_target("current", &[current.clone(), left], &settings, AT, None).is_none()
            );
        }
        // Reserved accounts stay out; Claude and Codex never guess.
        let reserved = store::Auto {
            reserved: vec!["unread".into()],
            ..Default::default()
        };
        let pair = [current.clone(), stale("unread", 0.0, None)];
        assert!(recovery_target("current", &pair, &reserved, AT, None).is_none());
        for provider in [Provider::Claude, Provider::Codex] {
            let mut pair = pair.clone();
            for (account, _) in &mut pair {
                account.provider = provider;
            }
            assert!(recovery_target("current", &pair, &settings, AT, None).is_none());
        }
    }

    #[test]
    fn recovery_only_uses_a_reserved_label_for_its_pin() {
        let mut entries = [
            entry(Provider::Claude, "held", 95.0, Some(AT + 1000), AT),
            entry(Provider::Claude, "other", 100.0, Some(AT + 1800), AT),
        ];
        let settings = store::Auto {
            reserved: vec!["held".into()],
            ..Default::default()
        };
        assert!(recovery_target("held", &entries, &settings, AT, None).is_none());
        assert!(quota_fallback(&entries[0].0, &entries, &settings, AT, None).is_none());
        for current in ["held", "other"] {
            assert_eq!(
                recovery_target(current, &entries, &settings, AT, Some("held"))
                    .map(|a| a.label.as_str()),
                Some("held")
            );
        }
        entries[0].1.usage.windows[0].used_percent = 100.0;
        entries[1].1.usage.windows[0].used_percent = 95.0;
        assert_eq!(
            recovery_target("held", &entries, &settings, AT, Some("held"))
                .map(|a| a.label.as_str()),
            Some("other")
        );
    }

    #[test]
    fn recovery_rechecks_weekly_quota_from_the_locked_cache_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let settings = store::Auto {
            threshold: 90.0,
            prefer: store::Prefer::WeeklyReset,
            ..Default::default()
        };
        let (current, exhausted) = entry(Provider::Claude, "current", 100.0, None, AT);
        let (first, verified) = entry(Provider::Claude, "chatgpt1", 61.0, Some(AT + 6000), AT);
        let (third, _) = entry(Provider::Claude, "chatgpt3", 100.0, None, AT);
        let mut state = store.load().unwrap();
        state.accounts = vec![current.clone(), first.clone(), third.clone()];
        store.save(&state).unwrap();
        let write_cache = |account: &Account, cache: &usage::Cached| {
            let path = store.profile(account.provider, &account.label).unwrap();
            store::json_write(&path.join("usage-cache.json"), cache).unwrap();
        };
        write_cache(&current, &exhausted);
        write_cache(&first, &verified);
        let full = |weekly: f64| {
            usage::parse_claude(&serde_json::json!({
                "five_hour": {"utilization":39},
                "seven_day": {
                    "utilization":weekly,
                    "resets_at":chrono::DateTime::from_timestamp((AT + 3000) as i64, 0)
                        .unwrap().to_rfc3339()
                }
            }))
            .unwrap()
        };
        let partial = usage::parse_claude(&serde_json::json!({
            "five_hour": {"utilization":39}, "seven_day":null
        }))
        .unwrap();
        let select = |rejected: &Rejected| {
            let _lock = store.lock().unwrap();
            let entries = entries_from_cache(&store, Provider::Claude).unwrap();
            let entries = rejected.filter_at(&store, "current", settings.threshold, entries, AT);
            recovery_target("current", &entries, &settings, AT, None).map(|a| a.label.clone())
        };
        let rejected = Rejected::default();
        let usable = usage::updated(usage::Cached::default(), Ok(full(80.0)), AT - 120);
        write_cache(&third, &usable);
        assert_eq!(select(&rejected).as_deref(), Some("chatgpt3"));
        let stale = usage::updated(
            usage::Cached::default(),
            Ok(full(80.0)),
            AT - store::DEFAULT_POLL_INTERVAL_SECONDS - 1,
        );
        write_cache(&third, &stale);
        assert_eq!(select(&rejected).as_deref(), Some("chatgpt1"));

        let full = usage::updated(usable, Ok(full(100.0)), AT - 60);
        write_cache(&third, &full);
        assert_eq!(select(&rejected).as_deref(), Some("chatgpt1"));
        let mut held = Rejected::default();
        let lapse = Lapse {
            at: AT - 60,
            count: 1,
            reset: Some(AT),
            resumed: false,
        };
        held.labels.insert(third.label.clone(), Some(lapse));
        assert_eq!(select(&held).as_deref(), Some("chatgpt1"));
        let verified_session_reset = usage::updated(full, Ok(partial.clone()), AT);
        write_cache(&third, &verified_session_reset);
        assert!(!lapse.lapsed(&verified_session_reset, 90.0, AT, None));
        assert_eq!(select(&held).as_deref(), Some("chatgpt1"));
        assert_eq!(select(&rejected).as_deref(), Some("chatgpt1"));

        let no_weekly_history = usage::updated(usage::Cached::default(), Ok(partial), AT);
        write_cache(&third, &no_weekly_history);
        assert_eq!(select(&rejected).as_deref(), Some("chatgpt1"));

        write_cache(&third, &verified_session_reset);
        write_cache(&first, &usage::Cached::default());
        assert_eq!(select(&rejected), None);
    }

    #[test]
    fn wake_watches_every_accounts_weekly_and_session_reset() {
        for provider in [Provider::Claude, Provider::Codex] {
            let mut entries = vec![
                entry(provider, "current", 100.0, Some(AT + 200), AT),
                entry(provider, "other", 100.0, Some(AT + 60), AT),
            ];
            entries[0].1.usage.windows.push(usage::Window {
                name: "session".into(),
                used_percent: 100.0,
                resets_at: Some(AT + 30),
                duration_minutes: Some(300),
                codex_slot: None,
            });
            let mut wake = Wake::new(17);
            wake.schedule(&entries, None, AT);
            assert!((AT + 31..=AT + 60).contains(&wake.next));
            assert!(!wake.due(AT + 29));
            assert!(wake.due(AT + 60));
        }
    }

    #[test]
    fn unknown_and_past_resets_keep_polling_without_spinning() {
        let mut wake = Wake::new(42);
        for reset in [None, Some(AT - 1)] {
            let mut entries = vec![entry(Provider::Claude, "current", 100.0, reset, AT - 600)];
            entries[0].1.next_poll_at = AT - 1;
            wake.schedule(&entries, None, AT);
            assert!((AT + 301..=AT + 330).contains(&wake.next));
            assert!(!wake.due(AT + 1));
        }
        wake.schedule(&[], Some(AT + 20), AT);
        assert!((AT + 21..=AT + 50).contains(&wake.next));
    }

    #[test]
    fn stalled_sessions_stagger_checks_and_observe_normal_cache_refreshes() {
        let entries = vec![entry(Provider::Codex, "current", 100.0, None, AT)];
        let times = (0..32)
            .map(|seed| {
                let mut wake = Wake::new(seed);
                wake.schedule(&entries, None, AT);
                assert!((AT + usage::TTL + 1..=AT + usage::TTL + 30).contains(&wake.next));
                wake.next
            })
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(times.len(), 30);
    }

    #[test]
    fn verified_reset_recovers_remaining_quota_at_or_above_the_soft_threshold() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        for provider in [Provider::Claude, Provider::Codex] {
            for recovered in ["current", "other"] {
                for used in [90.0, 95.0] {
                    let mut rejected = Rejected::default();
                    rejected.labels.insert(
                        recovered.into(),
                        Some(Lapse {
                            at: AT,
                            count: 3,
                            reset: Some(AT + 30),
                            resumed: false,
                        }),
                    );
                    let mut entries = vec![
                        entry(provider, "current", 100.0, Some(AT + 3600), AT + 30),
                        entry(provider, "other", 100.0, Some(AT + 3600), AT + 30),
                    ];
                    // The five-hour window reset, but the weekly window
                    // still reads at or above the soft switching threshold.
                    let (_, cache) = entries
                        .iter_mut()
                        .find(|(a, _)| a.label == recovered)
                        .unwrap();
                    cache.usage.windows[0].used_percent = used;
                    cache.usage.windows.push(usage::Window {
                        name: "session".into(),
                        used_percent: 0.0,
                        resets_at: Some(AT + 30 + 5 * 3600),
                        duration_minutes: Some(300),
                        codex_slot: None,
                    });
                    let entries = rejected.filter_at(&store, "current", 90.0, entries, AT + 30);
                    assert_eq!(
                        recovery_target(
                            "current",
                            &entries,
                            &store::Auto::default(),
                            AT + 30,
                            None
                        )
                        .map(|a| a.label.as_str()),
                        Some(recovered),
                        "{provider} {recovered} at {used}%"
                    );
                }
            }
        }
    }

    #[test]
    fn only_verified_post_reset_quota_releases_a_hold_early() {
        let lapse = Lapse {
            at: AT,
            count: 3,
            reset: Some(AT + 30),
            resumed: false,
        };
        let (_, mut fresh) = entry(Provider::Claude, "a", 4.0, Some(AT + 3600), AT + 30);
        assert!(lapse.lapsed(&fresh, 90.0, AT + 30, None));
        fresh.fetched_at = AT + 29;
        assert!(!lapse.lapsed(&fresh, 90.0, AT + 30, None));
        fresh.fetched_at = AT + 30;
        fresh.usage.windows[0].used_percent = 95.0;
        assert!(lapse.lapsed(&fresh, 90.0, AT + 30, None));
        fresh.usage.windows[0].used_percent = 100.0;
        assert!(!lapse.lapsed(&fresh, 90.0, AT + 30, None));
        fresh.usage.windows[0].used_percent = 4.0;
        fresh.error = Some("network".into());
        assert!(!lapse.lapsed(&fresh, 90.0, AT + 30, None));
    }

    #[test]
    fn the_first_verified_account_wakes_the_session_even_when_it_is_current() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        for provider in [Provider::Claude, Provider::Codex] {
            for first in ["current", "other"] {
                let mut rejected = Rejected::default();
                for label in ["current", "other"] {
                    rejected.labels.insert(
                        label.into(),
                        Some(Lapse {
                            at: AT,
                            count: 1,
                            reset: Some(AT + if label == first { 30 } else { 60 }),
                            resumed: false,
                        }),
                    );
                }
                let mut entries = vec![
                    entry(provider, "current", 100.0, Some(AT + 30), AT),
                    entry(provider, "other", 100.0, Some(AT + 30), AT),
                ];
                let choose = |entries, at| {
                    recovery_target(
                        "current",
                        &rejected.filter_at(&store, "current", 90.0, entries, at),
                        &store::Auto::default(),
                        at,
                        None,
                    )
                    .map(|a| a.label.clone())
                };
                // A timestamp passing is not evidence of usable quota.
                assert_eq!(choose(entries.clone(), AT + 30), None);
                let recovered = entries.iter_mut().find(|(a, _)| a.label == first).unwrap();
                recovered.1 = entry(provider, first, 3.0, Some(AT + 3600), AT + 30).1;
                assert_eq!(choose(entries, AT + 30).as_deref(), Some(first));
            }
        }
    }

    #[test]
    fn same_account_recovery_keeps_ordinary_holds_and_permanent_rejections() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let mut rejected = Rejected::default();
        rejected.labels.insert(
            "current".into(),
            Some(Lapse {
                at: AT,
                count: 1,
                reset: None,
                resumed: false,
            }),
        );
        let choose = |rejected: &Rejected, at| {
            let entries = rejected.filter_at(
                &store,
                "current",
                90.0,
                vec![entry(Provider::Codex, "current", 5.0, None, at)],
                at,
            );
            recovery_target("current", &entries, &store::Auto::default(), at, None)
                .map(|a| a.label.clone())
        };
        assert_eq!(choose(&rejected, AT + 10), None);
        assert_eq!(
            choose(&rejected, AT + LIMIT_HOLD).as_deref(),
            Some("current")
        );
        rejected.labels.insert("current".into(), None);
        assert_eq!(choose(&rejected, AT + LIMIT_HOLD_MAX), None);
    }
}

#[cfg(test)]
#[path = "runner/wake_process_tests.rs"]
mod wake_process_tests;

#[cfg(test)]
mod screen_gate_tests {
    use super::*;

    #[test]
    fn a_claude_screen_notice_without_a_transcript_needs_a_fresh_read() {
        // agy.4 review (Claude): "API Error: You've hit your usage limit."
        // on screen, no transcript known, 20% quota: never a switch while
        // the session runs, however long after launch.
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path().join("store")).unwrap();
        let account = Account {
            provider: Provider::Claude,
            label: "one".into(),
        };
        let mut limits = crate::limits::Limits::new(None);
        let screen = crate::terminal::ScreenLimits {
            notice: true,
            ..Default::default()
        };
        std::thread::sleep(crate::limits::UNCONFIRMED);
        for _ in 0..3 {
            assert!(!limit_seen(
                &store,
                &account,
                &mut limits,
                None,
                screen,
                None,
                Moment {
                    exited: None,
                    launched: None,
                    expecting_work: false,
                },
            ));
        }
    }

    #[test]
    fn rewrite_resume_session_updates_agy_claude_and_codex_ids() {
        let old = "10e970aa-ffe6-4301-8eb0-f0590a1bb6ec";
        let fresh = "31970350-f2a9-4cd4-abe3-46b9ad2afc9b";
        let agy_cmd = format!(
            "/home/wolf/.nix-profile/bin/aswap run agy --auto -- --mode auto --conversation {old}"
        );
        assert_eq!(
            rewrite_resume_session(&agy_cmd, Provider::Agy, fresh).as_deref(),
            Some(
                "/home/wolf/.nix-profile/bin/aswap run agy --auto -- --mode auto --conversation 31970350-f2a9-4cd4-abe3-46b9ad2afc9b"
            )
        );
        // Same ID is a no-op.
        assert_eq!(rewrite_resume_session(&agy_cmd, Provider::Agy, old), None);
        // Inline `--conversation=<id>` also works.
        let inline = format!("aswap run agy --auto -- --conversation={old} --mode auto");
        assert_eq!(
            rewrite_resume_session(&inline, Provider::Agy, fresh).as_deref(),
            Some(
                "aswap run agy --auto -- --conversation=31970350-f2a9-4cd4-abe3-46b9ad2afc9b --mode auto"
            )
        );
        // Claude `--resume` and Codex `resume`.
        let claude = format!("aswap run claude --auto -- --resume {old}");
        assert_eq!(
            rewrite_resume_session(&claude, Provider::Claude, fresh).as_deref(),
            Some("aswap run claude --auto -- --resume 31970350-f2a9-4cd4-abe3-46b9ad2afc9b")
        );
        let codex = format!("aswap run codex --auto -- resume {old}");
        assert_eq!(
            rewrite_resume_session(&codex, Provider::Codex, fresh).as_deref(),
            Some("aswap run codex --auto -- resume 31970350-f2a9-4cd4-abe3-46b9ad2afc9b")
        );
    }
}

#[cfg(test)]
#[path = "runner/incident_tests.rs"]
mod incident_tests;
