use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::time::Instant;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel,
};
use objc2_app_kit::*;
use objc2_foundation::*;

use crate::accounts::{self, AccountId};
use crate::api::{self, Credits, FetchResult, UsageWindow};
use crate::gauge;
use crate::keychain;
use crate::launch_agent;
use crate::notification;

// GCD FFI for dispatching closures back to the main thread.
unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

/// Run a closure on the main thread via GCD `dispatch_async`.
fn dispatch_main<F: FnOnce() + Send + 'static>(f: F) {
    let boxed: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(f));
    let raw = Box::into_raw(boxed) as *mut c_void;

    extern "C" fn trampoline(context: *mut c_void) {
        // SAFETY: `context` was created by `Box::into_raw` in `dispatch_main` and is
        // guaranteed to be called exactly once by GCD's `dispatch_async`.
        let boxed: Box<Box<dyn FnOnce() + Send>> = unsafe { Box::from_raw(context as *mut _) };
        boxed();
    }

    // SAFETY: `_dispatch_main_q` is the global main queue provided by libdispatch.
    // `dispatch_async_f` takes ownership of `raw` and calls `trampoline` exactly once.
    unsafe {
        dispatch_async_f(&_dispatch_main_q as *const c_void, raw, trampoline);
    }
}

/// A `Send`-safe handle to the `AppDelegate` for use in `dispatch_main` closures.
///
/// # Safety
/// The wrapped pointer must only be dereferenced on the main thread (via `dispatch_main`).
/// The `AppDelegate` instance must outlive all `MainThreadHandle` copies — guaranteed
/// because `AppDelegate` is `mem::forget`-ed in `run()` and lives for the process lifetime.
struct MainThreadHandle(usize);

// SAFETY: The pointer is never dereferenced off the main thread. Background threads
// only carry the handle; all dereferences happen inside `dispatch_main` closures which
// execute on the main thread via GCD.
unsafe impl Send for MainThreadHandle {}

impl MainThreadHandle {
    fn new(delegate: &AppDelegate) -> Self {
        Self(delegate as *const AppDelegate as usize)
    }

    /// Recover the `AppDelegate` reference. Must only be called on the main thread.
    ///
    /// # Safety
    /// Caller must be on the main thread and the `AppDelegate` must still be alive.
    unsafe fn get(&self) -> &AppDelegate {
        unsafe { &*(self.0 as *const AppDelegate) }
    }
}

const ICON_SIZE: f64 = 24.0;
const POLL_INTERVAL_DEFAULT: f64 = 120.0;
const POLL_INTERVAL_OPTIONS: &[u64] = &[60, 120, 300, 600];
const RATE_LIMIT_PAUSE_DEFAULT: u64 = 60;
const RATE_LIMIT_PAUSE_MAX: u64 = 600;
const LOG_CAPACITY: usize = 20;
const ALERT_THRESHOLD_DEFAULT: f64 = 0.95;
const ALERT_THRESHOLD_OPTIONS: &[u64] = &[75, 80, 85, 90, 95, 100];
const ALERT_THRESHOLD_7D_DEFAULT: f64 = 0.80;
const ALERT_THRESHOLD_CREDITS_DEFAULT: f64 = 0.80;
const ALERT_THRESHOLD_FABLE_DEFAULT: f64 = 0.80;
const SHOW_BOTH_WINDOWS_DEFAULT: bool = false;
const SHOW_CREDITS_DEFAULT: bool = false;
const SHOW_FABLE_DEFAULT: bool = false;

/// Persistable user preferences, backed by `NSUserDefaults`.
struct Preferences {
    poll_interval: f64,
    alert_threshold: f64,
    alert_threshold_7d: f64,
    alert_threshold_credits: f64,
    alert_threshold_fable: f64,
    polling_enabled: bool,
    show_both_windows: bool,
    show_credits: bool,
    show_fable: bool,
    /// Config dirs beyond the default `~/.claude`, in the order they were added.
    extra_config_dirs: Vec<String>,
}

/// Outcome of comparing a window's utilization against its alert threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlertDecision {
    Fire,
    Reset,
    None,
}

/// Pure decision logic for whether an alert should fire, reset, or do nothing.
///
/// `threshold > 1.0` means alerts are disabled for this window. Otherwise: fire
/// when usage crosses at/above the threshold and hasn't already fired; reset the
/// fired flag once usage drops back below the threshold.
fn alert_decision(util: f64, threshold: f64, already_fired: bool) -> AlertDecision {
    if threshold > 1.0 {
        return AlertDecision::None;
    }
    if util >= threshold && !already_fired {
        AlertDecision::Fire
    } else if util < threshold && already_fired {
        AlertDecision::Reset
    } else {
        AlertDecision::None
    }
}

/// Find the usage window with the given label, if present.
fn find_window(windows: &[UsageWindow], label: &str) -> Option<UsageWindow> {
    windows.iter().find(|w| w.label == label).cloned()
}

/// True when the primary window is itself the 7d window. The primary falls back to the
/// first window returned by the API when no 5h window is present, so the two can coincide;
/// callers must then avoid treating 7d as a distinct second window.
fn primary_is_seven_day(primary: &Option<UsageWindow>) -> bool {
    primary.as_ref().is_some_and(|w| w.label == "7d")
}

/// Which threshold/fired-flag pair governs a window being checked for an alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlertSlot {
    FiveHour,
    SevenDay,
    Fable,
}

/// Pair each window that needs an alert check with the slot that governs it.
///
/// Normally that is the primary window on the 5h slot plus the 7d window on the 7d slot.
/// When the API omits the 5h window the primary falls back to the first window, which may
/// itself be the 7d one — that window must then be governed by the 7d threshold, and must
/// not also be checked a second time via the 7d slot. The Fable weekly limit, when the
/// API reports one, is checked on its own slot.
fn alert_checks(
    primary: &Option<UsageWindow>,
    windows: &[UsageWindow],
) -> Vec<(UsageWindow, AlertSlot)> {
    let mut checks: Vec<(UsageWindow, AlertSlot)> = Vec::new();
    if let Some(p) = primary.clone() {
        let slot = if p.label == "7d" {
            AlertSlot::SevenDay
        } else if p.key == api::FABLE_KEY {
            AlertSlot::Fable
        } else {
            AlertSlot::FiveHour
        };
        checks.push((p, slot));
    }
    let seven_day_covered = checks.iter().any(|(_, s)| *s == AlertSlot::SevenDay);
    if !seven_day_covered && let Some(w) = find_window(windows, "7d") {
        checks.push((w, AlertSlot::SevenDay));
    }
    let fable_covered = checks.iter().any(|(_, s)| *s == AlertSlot::Fable);
    if !fable_covered && let Some(w) = windows.iter().find(|w| w.key == api::FABLE_KEY) {
        checks.push((w.clone(), AlertSlot::Fable));
    }
    checks
}

/// Notification/log text for a credits alert, e.g.
/// `Usage credits at 85% of the monthly cap — £45.00 left`.
fn credits_alert_body(credits: &Credits) -> String {
    format!(
        "Usage credits at {}% of the monthly cap \u{2014} {} left",
        (credits.utilization * 100.0) as u32,
        api::format_money(
            credits.remaining_minor(),
            &credits.currency,
            credits.exponent
        )
    )
}

/// Which icon variant `refresh_icon` should draw. Per-account error and rate-limit
/// states are drawn within `Normal`; `Paused` is polling switched off altogether.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IconMode {
    Normal,
    Paused,
}

/// Which dials to draw for each account, from the menu toggles.
#[derive(Debug, Clone, Copy)]
struct DialPrefs {
    show_both_windows: bool,
    show_fable: bool,
    show_credits: bool,
}

/// One Claude Code login and everything the app tracks for it.
struct Account {
    id: AccountId,
    last_windows: Vec<UsageWindow>,
    last_primary: Option<UsageWindow>,
    last_credits: Option<Credits>,
    /// Whether the last Keychain read found a login. Starts true so a fresh account
    /// isn't hidden before it has been checked.
    has_credentials: bool,
    /// Whether the most recent fetch failed.
    errored: bool,
    /// Whether a fetch has been attempted for this account yet.
    attempted: bool,
    rate_limit_resume: Option<Instant>,
    rate_limit_backoff: u32,
    cached_token: Option<String>,
    cached_token_expires: Option<Instant>,
    cached_creds_fingerprint: Option<String>,
    alert_fired: bool,
    alert_fired_7d: bool,
    alert_fired_credits: bool,
    alert_fired_fable: bool,
}

impl Account {
    fn new(id: AccountId) -> Self {
        Self {
            id,
            last_windows: Vec::new(),
            last_primary: None,
            last_credits: None,
            has_credentials: true,
            errored: false,
            attempted: false,
            rate_limit_resume: None,
            rate_limit_backoff: 0,
            cached_token: None,
            cached_token_expires: None,
            cached_creds_fingerprint: None,
            alert_fired: false,
            alert_fired_7d: false,
            alert_fired_credits: false,
            alert_fired_fable: false,
        }
    }

    fn is_rate_limited(&self, now: Instant) -> bool {
        self.rate_limit_resume.is_some_and(|r| now < r)
    }

    /// Gauges for this account, left to right: the primary window (with a muted 7d
    /// underlay when the 7d gauge isn't shown separately), then 7d, Fable and credits.
    fn gauge_specs(&self, prefs: DialPrefs) -> Vec<gauge::GaugeSpec> {
        let primary = self
            .last_primary
            .as_ref()
            .map(|w| w.utilization)
            .unwrap_or(0.0);
        // Suppress the 7d value when the primary window already is the 7d one, so it
        // can't be rendered twice.
        let seven_d = if primary_is_seven_day(&self.last_primary) {
            None
        } else {
            find_window(&self.last_windows, "7d").map(|w| w.utilization)
        };
        let mut specs = vec![gauge::GaugeSpec {
            primary,
            // 7d renders either as its own gauge or as a muted underlay, never both.
            secondary: if prefs.show_both_windows {
                None
            } else {
                seven_d
            },
        }];
        if prefs.show_both_windows
            && let Some(s) = seven_d
        {
            specs.push(gauge::GaugeSpec {
                primary: s,
                secondary: None,
            });
        }
        // When Fable is the only limit the primary dial already is the Fable one.
        let primary_is_fable = self
            .last_primary
            .as_ref()
            .is_some_and(|w| w.key == api::FABLE_KEY);
        if prefs.show_fable
            && !primary_is_fable
            && let Some(w) = self.last_windows.iter().find(|w| w.key == api::FABLE_KEY)
        {
            specs.push(gauge::GaugeSpec {
                primary: w.utilization,
                secondary: None,
            });
        }
        if prefs.show_credits
            && let Some(ref c) = self.last_credits
            && c.enabled
        {
            specs.push(gauge::GaugeSpec {
                primary: c.utilization,
                secondary: None,
            });
        }
        specs
    }

    /// The dials to draw for this account. Stale data beats a status dial: an account
    /// that errors or is rate limited keeps showing its last known usage.
    fn dials(&self, prefs: DialPrefs, now: Instant) -> Vec<gauge::Dial> {
        if self.last_windows.is_empty() {
            if self.is_rate_limited(now) {
                return vec![gauge::Dial::Paused];
            }
            if self.errored {
                return vec![gauge::Dial::Error];
            }
        }
        self.gauge_specs(prefs)
            .into_iter()
            .map(gauge::Dial::Gauge)
            .collect()
    }

    /// Whether a fetch cycle of `scope` should include this account.
    fn is_due(&self, scope: FetchScope, now: Instant) -> bool {
        if self.is_rate_limited(now) {
            return false;
        }
        match scope {
            FetchScope::Due => true,
            FetchScope::Catchup => !self.attempted || self.rate_limit_resume.is_some(),
        }
    }

    /// One-line usage summary for the status-item tooltip. The menu bar keeps showing
    /// last known usage when a fetch fails or is rate limited, so say so here.
    fn summary(&self, now: Instant) -> String {
        if self.last_windows.is_empty() {
            return if !self.has_credentials {
                "no login"
            } else if self.is_rate_limited(now) {
                "rate limited"
            } else if self.errored {
                "error"
            } else {
                "loading"
            }
            .to_string();
        }
        let usage = self
            .last_windows
            .iter()
            .filter(|w| w.label == "5h" || w.label == "7d" || w.key == api::FABLE_KEY)
            .map(|w| format!("{} {}%", w.label, (w.utilization * 100.0) as i32))
            .collect::<Vec<_>>()
            .join(" \u{b7} ");
        if self.is_rate_limited(now) {
            format!("{usage} (rate limited, may be stale)")
        } else if self.errored {
            format!("{usage} (last fetch failed, may be stale)")
        } else {
            usage
        }
    }
}

/// Accounts to show: all of them, except that the default account is dropped when it
/// has no login and other accounts are configured — someone who only uses custom config
/// dirs shouldn't carry a permanent error dial.
fn visible_accounts(accounts: &[Account]) -> Vec<&Account> {
    let multiple = accounts.len() > 1;
    accounts
        .iter()
        .filter(|a| !(multiple && a.id.config_dir.is_none() && !a.has_credentials))
        .collect()
}

/// Build the account list for a set of extra config dirs, carrying over the state of
/// any account that already exists so a list change doesn't drop data or caches.
fn build_accounts(extra_dirs: &[String], mut existing: Vec<Account>) -> Vec<Account> {
    std::iter::once(None)
        .chain(extra_dirs.iter().cloned().map(Some))
        .map(|dir| {
            match existing
                .iter()
                .position(|a| a.id.config_dir == dir)
                .map(|i| existing.remove(i))
            {
                Some(a) => a,
                None => Account::new(AccountId::new(dir)),
            }
        })
        .collect()
}

/// Whether account names are needed to tell sections, alerts and log lines apart:
/// only when more than one account is actually shown.
fn shows_account_names(accounts: &[Account]) -> bool {
    visible_accounts(accounts).len() > 1
}

/// Prefix for account-specific log lines, only needed once there's a choice.
fn account_tag(multiple: bool, label: &str) -> String {
    if multiple {
        format!("[{label}] ")
    } else {
        String::new()
    }
}

/// Work for one account in a fetch cycle, gathered on the main thread. The Keychain
/// read happens on the background thread, since `security` is a subprocess per account.
struct FetchJob {
    service: String,
    /// The cached token, if it hasn't reached its expiry.
    cached_token: Option<String>,
    /// Fingerprint of the Keychain entry the cached token came from.
    cached_fingerprint: Option<String>,
}

/// What a background fetch produced for one account.
struct FetchReport {
    service: String,
    /// Fingerprint of the Keychain entry read this cycle; `None` when there's no login.
    fingerprint: Option<String>,
    outcome: FetchOutcome,
}

enum FetchOutcome {
    /// No Keychain login: nothing was fetched.
    NoCredentials,
    NoToken,
    Fetched {
        /// A freshly obtained token and its lifetime, to cache.
        new_token: Option<(String, Option<u64>)>,
        result: FetchResult,
    },
}

/// Runs on the background thread: read the Keychain, get a token and fetch usage.
fn run_fetch_job(job: FetchJob) -> FetchReport {
    let credentials = keychain::read_credentials(&job.service);
    let fingerprint = credentials.as_ref().map(creds_fingerprint);
    let outcome = fetch_outcome(
        job.cached_token,
        job.cached_fingerprint.as_deref(),
        credentials.as_ref(),
        fingerprint.as_deref(),
        api::get_access_token,
        api::fetch_usage,
    );
    FetchReport {
        service: job.service,
        fingerprint,
        outcome,
    }
}

/// Pick a token and fetch with it. A logged-out account fetches nothing even if a
/// cached token is still valid, so it is never both hidden and still polled. The
/// cached token is reused only while the Keychain entry it came from is unchanged.
fn fetch_outcome(
    cached_token: Option<String>,
    cached_fingerprint: Option<&str>,
    credentials: Option<&serde_json::Value>,
    fingerprint: Option<&str>,
    get_token: impl FnOnce(&serde_json::Value) -> Option<api::TokenResult>,
    fetch: impl FnOnce(&str) -> FetchResult,
) -> FetchOutcome {
    let Some(credentials) = credentials else {
        return FetchOutcome::NoCredentials;
    };
    let reusable = cached_token.filter(|_| cached_fingerprint == fingerprint);
    let (token, new_token) = match reusable {
        Some(token) => (token, None),
        None => match get_token(credentials) {
            Some(r) => (
                r.access_token.clone(),
                Some((r.access_token, r.expires_in_secs)),
            ),
            None => return FetchOutcome::NoToken,
        },
    };
    FetchOutcome::Fetched {
        new_token,
        result: fetch(&token),
    }
}

/// Which accounts a fetch cycle covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchScope {
    /// Every account not currently paused by a rate limit.
    Due,
    /// Only accounts whose rate-limit pause has ended or that have never been fetched
    /// (just added), so the resume timer and adding an account don't pull the others
    /// forward off their normal schedule.
    Catchup,
}

/// How long to pause an account after its `attempt`th consecutive 429: the server's
/// retry-after when given, otherwise exponential backoff; capped either way.
fn rate_limit_pause(retry_after: u64, attempt: u32) -> u64 {
    if retry_after > 0 {
        retry_after.min(RATE_LIMIT_PAUSE_MAX)
    } else {
        RATE_LIMIT_PAUSE_DEFAULT
            .saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1)))
            .min(RATE_LIMIT_PAUSE_MAX)
    }
}

/// Ivars wrapper: `fetch_in_progress` is a `Cell<bool>` so it can be checked/set
/// without borrowing the full `AppState` through the `RefCell`, eliminating a class
/// of potential borrow panics.
pub struct AppIvars {
    state: RefCell<AppState>,
    fetch_in_progress: Cell<bool>,
    /// A catch-up fetch was asked for while another fetch was running; run it when
    /// that one finishes.
    catchup_pending: Cell<bool>,
}

pub struct AppState {
    mtm: MainThreadMarker,
    status_item: Option<Retained<NSStatusItem>>,
    menu: Option<Retained<NSMenu>>,
    poll_interval: f64,
    poll_timer: Option<Retained<NSTimer>>,
    polling_enabled: bool,
    /// The default account first, then extra config dirs in the order added.
    accounts: Vec<Account>,
    /// Fires when the earliest per-account rate-limit pause ends.
    rate_limit_timer: Option<Retained<NSTimer>>,
    /// Redraws the menu's rate-limit countdowns while any account is paused.
    rate_limit_countdown_timer: Option<Retained<NSTimer>>,
    log_buffer: Vec<String>,
    log_write_count: u32,
    alert_threshold: f64,
    alert_threshold_7d: f64,
    alert_threshold_credits: f64,
    alert_threshold_fable: f64,
    show_both_windows: bool,
    show_credits: bool,
    show_fable: bool,
}

impl AppState {
    /// Snapshot the persistable subset of state into a `Preferences` for `save_preferences`.
    fn to_preferences(&self) -> Preferences {
        Preferences {
            poll_interval: self.poll_interval,
            alert_threshold: self.alert_threshold,
            alert_threshold_7d: self.alert_threshold_7d,
            alert_threshold_credits: self.alert_threshold_credits,
            alert_threshold_fable: self.alert_threshold_fable,
            polling_enabled: self.polling_enabled,
            show_both_windows: self.show_both_windows,
            show_credits: self.show_credits,
            show_fable: self.show_fable,
            extra_config_dirs: self.extra_config_dirs(),
        }
    }

    fn dial_prefs(&self) -> DialPrefs {
        DialPrefs {
            show_both_windows: self.show_both_windows,
            show_fable: self.show_fable,
            show_credits: self.show_credits,
        }
    }

    fn extra_config_dirs(&self) -> Vec<String> {
        self.accounts
            .iter()
            .filter_map(|a| a.id.config_dir.clone())
            .collect()
    }

    /// Dial groups to draw in the status bar, one per visible account.
    fn dial_groups(&self) -> Vec<Vec<gauge::Dial>> {
        let prefs = self.dial_prefs();
        let now = Instant::now();
        visible_accounts(&self.accounts)
            .into_iter()
            .map(|a| a.dials(prefs, now))
            .collect()
    }

    fn push_log(&mut self, msg: String) {
        if self.log_buffer.len() >= LOG_CAPACITY {
            self.log_buffer.remove(0);
        }
        // Append to log file
        let log_path = launch_agent::log_file_path();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
            let _ = writeln!(f, "{}", msg);
        }
        // Check for rotation every 100 writes
        self.log_write_count += 1;
        if self.log_write_count >= 100 {
            self.log_write_count = 0;
            launch_agent::rotate_log_if_needed();
        }
        self.log_buffer.push(msg);
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AppDelegate"]
    #[ivars = AppIvars]
    pub struct AppDelegate;

    impl AppDelegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            self.setup();
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _notification: &NSNotification) {
            // Invalidate all timers to prevent them firing during teardown.
            // AppState is inside a mem::forget-ed delegate so Drop never runs.
            let state = self.ivars().state.borrow();
            if let Some(ref timer) = state.poll_timer {
                timer.invalidate();
            }
            if let Some(ref timer) = state.rate_limit_timer {
                timer.invalidate();
            }
            if let Some(ref timer) = state.rate_limit_countdown_timer {
                timer.invalidate();
            }
            drop(state);
            launch_agent::cleanup_if_uninstalled();
        }

        #[unsafe(method(tick:))]
        fn tick(&self, _timer: &NSTimer) {
            // If the .app bundle was deleted, clean up and quit
            if !std::path::Path::new("/Applications/Claude-o-Meter.app").exists() {
                launch_agent::cleanup_if_uninstalled();
                let state = self.ivars().state.borrow();
                let app = NSApplication::sharedApplication(state.mtm);
                app.terminate(None);
                return;
            }

            let state = self.ivars().state.borrow();
            if !state.polling_enabled {
                return;
            }
            drop(state);
            self.fetch_and_update(FetchScope::Due);
        }

        #[unsafe(method(refresh:))]
        fn refresh(&self, _sender: &AnyObject) {
            self.clear_rate_limit();
            self.fetch_and_update(FetchScope::Due);
        }

        #[unsafe(method(togglePolling:))]
        fn toggle_polling(&self, _sender: &AnyObject) {
            let mut state = self.ivars().state.borrow_mut();
            state.polling_enabled = !state.polling_enabled;

            if state.polling_enabled {
                state.push_log(format!("{} Polling enabled", timestamp()));
                let interval = state.poll_interval;
                drop(state);
                self.start_timer(interval);
                self.refresh_icon(IconMode::Normal);
            } else {
                state.push_log(format!("{} Polling disabled", timestamp()));
                if let Some(ref timer) = state.poll_timer {
                    timer.invalidate();
                }
                state.poll_timer = None;
                drop(state);
                self.refresh_icon(IconMode::Paused);
            }
            let state = self.ivars().state.borrow();
            let prefs = state.to_preferences();
            drop(state);
            save_preferences(&prefs);
            self.rebuild_menu();
        }

        #[unsafe(method(setInterval60:))]
        fn set_interval_60(&self, _sender: &AnyObject) { self.set_interval(60.0); }
        #[unsafe(method(setInterval120:))]
        fn set_interval_120(&self, _sender: &AnyObject) { self.set_interval(120.0); }
        #[unsafe(method(setInterval300:))]
        fn set_interval_300(&self, _sender: &AnyObject) { self.set_interval(300.0); }
        #[unsafe(method(setInterval600:))]
        fn set_interval_600(&self, _sender: &AnyObject) { self.set_interval(600.0); }

        #[unsafe(method(setAlert75:))]
        fn set_alert_75(&self, _sender: &AnyObject) { self.set_alert_threshold(0.75); }
        #[unsafe(method(setAlert80:))]
        fn set_alert_80(&self, _sender: &AnyObject) { self.set_alert_threshold(0.80); }
        #[unsafe(method(setAlert85:))]
        fn set_alert_85(&self, _sender: &AnyObject) { self.set_alert_threshold(0.85); }
        #[unsafe(method(setAlert90:))]
        fn set_alert_90(&self, _sender: &AnyObject) { self.set_alert_threshold(0.90); }
        #[unsafe(method(setAlert95:))]
        fn set_alert_95(&self, _sender: &AnyObject) { self.set_alert_threshold(0.95); }
        #[unsafe(method(setAlert100:))]
        fn set_alert_100(&self, _sender: &AnyObject) { self.set_alert_threshold(1.01); }

        #[unsafe(method(setAlert7d75:))]
        fn set_alert_7d_75(&self, _sender: &AnyObject) { self.set_alert_threshold_7d(0.75); }
        #[unsafe(method(setAlert7d80:))]
        fn set_alert_7d_80(&self, _sender: &AnyObject) { self.set_alert_threshold_7d(0.80); }
        #[unsafe(method(setAlert7d85:))]
        fn set_alert_7d_85(&self, _sender: &AnyObject) { self.set_alert_threshold_7d(0.85); }
        #[unsafe(method(setAlert7d90:))]
        fn set_alert_7d_90(&self, _sender: &AnyObject) { self.set_alert_threshold_7d(0.90); }
        #[unsafe(method(setAlert7d95:))]
        fn set_alert_7d_95(&self, _sender: &AnyObject) { self.set_alert_threshold_7d(0.95); }
        #[unsafe(method(setAlert7d100:))]
        fn set_alert_7d_100(&self, _sender: &AnyObject) { self.set_alert_threshold_7d(1.01); }

        #[unsafe(method(setAlertCredits75:))]
        fn set_alert_credits_75(&self, _sender: &AnyObject) { self.set_alert_threshold_credits(0.75); }
        #[unsafe(method(setAlertCredits80:))]
        fn set_alert_credits_80(&self, _sender: &AnyObject) { self.set_alert_threshold_credits(0.80); }
        #[unsafe(method(setAlertCredits85:))]
        fn set_alert_credits_85(&self, _sender: &AnyObject) { self.set_alert_threshold_credits(0.85); }
        #[unsafe(method(setAlertCredits90:))]
        fn set_alert_credits_90(&self, _sender: &AnyObject) { self.set_alert_threshold_credits(0.90); }
        #[unsafe(method(setAlertCredits95:))]
        fn set_alert_credits_95(&self, _sender: &AnyObject) { self.set_alert_threshold_credits(0.95); }
        #[unsafe(method(setAlertCredits100:))]
        fn set_alert_credits_100(&self, _sender: &AnyObject) { self.set_alert_threshold_credits(1.01); }

        #[unsafe(method(setAlertFable75:))]
        fn set_alert_fable_75(&self, _sender: &AnyObject) { self.set_alert_threshold_fable(0.75); }
        #[unsafe(method(setAlertFable80:))]
        fn set_alert_fable_80(&self, _sender: &AnyObject) { self.set_alert_threshold_fable(0.80); }
        #[unsafe(method(setAlertFable85:))]
        fn set_alert_fable_85(&self, _sender: &AnyObject) { self.set_alert_threshold_fable(0.85); }
        #[unsafe(method(setAlertFable90:))]
        fn set_alert_fable_90(&self, _sender: &AnyObject) { self.set_alert_threshold_fable(0.90); }
        #[unsafe(method(setAlertFable95:))]
        fn set_alert_fable_95(&self, _sender: &AnyObject) { self.set_alert_threshold_fable(0.95); }
        #[unsafe(method(setAlertFable100:))]
        fn set_alert_fable_100(&self, _sender: &AnyObject) { self.set_alert_threshold_fable(1.01); }

        #[unsafe(method(toggleShowBoth:))]
        fn toggle_show_both_action(&self, _sender: &AnyObject) { self.toggle_show_both(); }

        #[unsafe(method(toggleShowCredits:))]
        fn toggle_show_credits_action(&self, _sender: &AnyObject) { self.toggle_show_credits(); }

        #[unsafe(method(toggleShowFable:))]
        fn toggle_show_fable_action(&self, _sender: &AnyObject) { self.toggle_show_fable(); }

        #[unsafe(method(addAccount:))]
        fn add_account_action(&self, _sender: &AnyObject) { self.add_account(); }

        /// The sender's tag is the index into the extra config dirs.
        #[unsafe(method(removeAccount:))]
        fn remove_account_action(&self, sender: &AnyObject) {
            let tag: isize = unsafe { msg_send![sender, tag] };
            if let Ok(index) = usize::try_from(tag) {
                self.remove_account(index);
            }
        }

        #[unsafe(method(toggleLoginItem:))]
        fn toggle_login_item(&self, _sender: &AnyObject) {
            if launch_agent::is_enabled() {
                launch_agent::disable();
            } else {
                launch_agent::enable();
            }
            self.rebuild_menu();
        }

        #[unsafe(method(rateLimitResume:))]
        fn rate_limit_resume(&self, _timer: &NSTimer) {
            let mut state = self.ivars().state.borrow_mut();
            state.push_log(format!("{} Rate-limit pause expired, resuming", timestamp()));
            state.rate_limit_timer = None;
            drop(state);
            self.fetch_and_update(FetchScope::Catchup);
        }

        #[unsafe(method(rateLimitCountdown:))]
        fn rate_limit_countdown(&self, _timer: &NSTimer) {
            let state = self.ivars().state.borrow();
            let now = Instant::now();
            if state.accounts.iter().any(|a| a.is_rate_limited(now)) {
                drop(state);
                self.rebuild_menu();
            }
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: &AnyObject) {
            let state = self.ivars().state.borrow();
            let app = NSApplication::sharedApplication(state.mtm);
            app.terminate(None);
        }
    }
);

impl AppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // Load saved preferences
        let prefs = load_preferences();

        let this = mtm.alloc::<AppDelegate>();
        let this = this.set_ivars(AppIvars {
            state: RefCell::new(AppState {
                mtm,
                status_item: None,
                menu: None,
                poll_interval: prefs.poll_interval,
                poll_timer: None,
                polling_enabled: prefs.polling_enabled,
                accounts: build_accounts(&prefs.extra_config_dirs, Vec::new()),
                rate_limit_timer: None,
                rate_limit_countdown_timer: None,
                log_buffer: Vec::new(),
                log_write_count: 0,
                alert_threshold: prefs.alert_threshold,
                alert_threshold_7d: prefs.alert_threshold_7d,
                alert_threshold_credits: prefs.alert_threshold_credits,
                alert_threshold_fable: prefs.alert_threshold_fable,
                show_both_windows: prefs.show_both_windows,
                show_credits: prefs.show_credits,
                show_fable: prefs.show_fable,
            }),
            fetch_in_progress: Cell::new(false),
            catchup_pending: Cell::new(false),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn mtm(&self) -> MainThreadMarker {
        self.ivars().state.borrow().mtm
    }

    fn setup(&self) {
        let _ = std::fs::create_dir_all(launch_agent::log_dir());
        launch_agent::rotate_log_if_needed();
        notification::request_authorization();

        let mtm = self.mtm();
        unsafe {
            let status_bar = NSStatusBar::systemStatusBar();
            let status_item = status_bar.statusItemWithLength(NSVariableStatusItemLength);

            if let Some(button) = status_item.button(mtm) {
                let groups = self.ivars().state.borrow().dial_groups();
                button.setImage(Some(&gauge::create_dial_groups_icon(groups, ICON_SIZE)));
                button.setTitle(&NSString::from_str(""));
            }

            let menu = NSMenu::new(mtm);
            menu.setAutoenablesItems(false);
            status_item.setMenu(Some(&menu));

            {
                let mut state = self.ivars().state.borrow_mut();
                state.status_item = Some(status_item);
                state.menu = Some(menu);
                state.push_log(format!("{} Claude Meter starting...", timestamp()));
            }

            self.rebuild_menu();

            let this: Retained<NSObject> = Retained::into_super(self.retain());
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                2.0,
                &this,
                sel!(tick:),
                None,
                false,
            );

            let state = self.ivars().state.borrow();
            let saved_interval = state.poll_interval;
            let polling = state.polling_enabled;
            drop(state);

            if polling {
                self.start_timer(saved_interval);
            } else {
                self.refresh_icon(IconMode::Paused);
            }
        }
    }

    fn start_timer(&self, interval: f64) {
        let mut state = self.ivars().state.borrow_mut();
        if let Some(ref timer) = state.poll_timer {
            timer.invalidate();
        }
        state.poll_interval = interval;
        unsafe {
            let this: Retained<NSObject> = Retained::into_super(self.retain());
            state.poll_timer = Some(
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    interval,
                    &this,
                    sel!(tick:),
                    None,
                    true,
                ),
            );
        }
    }

    fn set_alert_threshold(&self, threshold: f64) {
        self.set_threshold(threshold, "5h", |s| {
            s.alert_threshold = threshold;
            s.accounts.iter_mut().for_each(|a| a.alert_fired = false);
        });
    }

    fn set_alert_threshold_7d(&self, threshold: f64) {
        self.set_threshold(threshold, "7d", |s| {
            s.alert_threshold_7d = threshold;
            s.accounts.iter_mut().for_each(|a| a.alert_fired_7d = false);
        });
    }

    fn set_alert_threshold_credits(&self, threshold: f64) {
        self.set_threshold(threshold, "Credits", |s| {
            s.alert_threshold_credits = threshold;
            s.accounts
                .iter_mut()
                .for_each(|a| a.alert_fired_credits = false);
        });
    }

    fn set_alert_threshold_fable(&self, threshold: f64) {
        self.set_threshold(threshold, "Fable", |s| {
            s.alert_threshold_fable = threshold;
            s.accounts
                .iter_mut()
                .for_each(|a| a.alert_fired_fable = false);
        });
    }

    /// Apply an alert threshold change: store it, clear the fired flag, persist, then
    /// re-check immediately so a threshold dropped below current usage fires at once.
    fn set_threshold(&self, threshold: f64, label: &str, apply: impl FnOnce(&mut AppState)) {
        let mut state = self.ivars().state.borrow_mut();
        apply(&mut state);
        if threshold > 1.0 {
            state.push_log(format!("{} {} usage alert disabled", timestamp(), label));
        } else {
            state.push_log(format!(
                "{} {} alert threshold set to {}%",
                timestamp(),
                label,
                (threshold * 100.0) as u32
            ));
        }
        let prefs = state.to_preferences();
        drop(state);
        save_preferences(&prefs);
        self.check_and_fire_alert();
        self.rebuild_menu();
    }

    /// For every account, check the 5h, 7d and Fable windows plus usage credits against their
    /// alert thresholds, firing or resetting each independently.
    fn check_and_fire_alert(&self) {
        let mut state = self.ivars().state.borrow_mut();
        let thresholds = (
            state.alert_threshold,
            state.alert_threshold_7d,
            state.alert_threshold_credits,
            state.alert_threshold_fable,
        );
        let multiple = shows_account_names(&state.accounts);

        let mut logs: Vec<String> = Vec::new();
        let mut to_notify: Vec<(String, String)> = Vec::new();
        for acct in state.accounts.iter_mut() {
            // Name the account in alerts only when there's more than one to confuse.
            let who = if multiple {
                format!("{}: ", acct.id.label)
            } else {
                String::new()
            };
            let checks = alert_checks(&acct.last_primary, &acct.last_windows);
            for (window, slot) in checks {
                let (threshold, already_fired) = match slot {
                    AlertSlot::FiveHour => (thresholds.0, acct.alert_fired),
                    AlertSlot::SevenDay => (thresholds.1, acct.alert_fired_7d),
                    AlertSlot::Fable => (thresholds.3, acct.alert_fired_fable),
                };
                match alert_decision(window.utilization, threshold, already_fired) {
                    AlertDecision::Fire => {
                        match slot {
                            AlertSlot::FiveHour => acct.alert_fired = true,
                            AlertSlot::SevenDay => acct.alert_fired_7d = true,
                            AlertSlot::Fable => acct.alert_fired_fable = true,
                        }
                        let pct = (window.utilization * 100.0) as u32;
                        logs.push(format!(
                            "{} Alert: {}{} usage at {}%",
                            timestamp(),
                            who,
                            window.label,
                            pct
                        ));
                        to_notify.push((
                            format!("{}|{}", acct.id.service, window.label),
                            format!("{}{} window usage is at {}%", who, window.label, pct),
                        ));
                    }
                    AlertDecision::Reset => match slot {
                        AlertSlot::FiveHour => acct.alert_fired = false,
                        AlertSlot::SevenDay => acct.alert_fired_7d = false,
                        AlertSlot::Fable => acct.alert_fired_fable = false,
                    },
                    AlertDecision::None => {}
                }
            }

            // Credits are spend against a monthly cap rather than a usage window, so
            // they carry their own threshold and are only checked while switched on.
            match acct.last_credits.clone().filter(|c| c.enabled) {
                Some(credits) => {
                    match alert_decision(
                        credits.utilization,
                        thresholds.2,
                        acct.alert_fired_credits,
                    ) {
                        AlertDecision::Fire => {
                            acct.alert_fired_credits = true;
                            let body = format!("{}{}", who, credits_alert_body(&credits));
                            logs.push(format!("{} Alert: {}", timestamp(), body));
                            to_notify.push((format!("{}|Credits", acct.id.service), body));
                        }
                        AlertDecision::Reset => acct.alert_fired_credits = false,
                        AlertDecision::None => {}
                    }
                }
                // Credits disabled or absent: clear the fired flag so re-enabling at the
                // same or higher utilization can fire again immediately.
                None => acct.alert_fired_credits = false,
            }
        }
        for line in logs {
            state.push_log(line);
        }
        drop(state);

        for (id, body) in &to_notify {
            notification::post(id, "Claude Meter", "Usage alert", body);
        }
    }

    fn set_interval(&self, seconds: f64) {
        let mut state = self.ivars().state.borrow_mut();
        state.push_log(format!(
            "{} Poll interval changed to {}s",
            timestamp(),
            seconds as u64
        ));
        state.poll_interval = seconds;
        let prefs = state.to_preferences();
        drop(state);
        self.start_timer(seconds);
        save_preferences(&prefs);
        self.rebuild_menu();
    }

    fn toggle_show_both(&self) {
        self.toggle_dial("Show both windows", |s| {
            s.show_both_windows = !s.show_both_windows;
            s.show_both_windows
        });
    }

    fn toggle_show_credits(&self) {
        self.toggle_dial("Show credits", |s| {
            s.show_credits = !s.show_credits;
            s.show_credits
        });
    }

    fn toggle_show_fable(&self) {
        self.toggle_dial("Show Fable", |s| {
            s.show_fable = !s.show_fable;
            s.show_fable
        });
    }

    /// Flip a status-bar dial preference, persist it, and redraw icon and menu.
    fn toggle_dial(&self, log_label: &str, flip: impl FnOnce(&mut AppState) -> bool) {
        let mut state = self.ivars().state.borrow_mut();
        let enabled = flip(&mut state);
        state.push_log(format!(
            "{} {}: {}",
            timestamp(),
            log_label,
            if enabled { "on" } else { "off" }
        ));
        let prefs = state.to_preferences();
        drop(state);
        save_preferences(&prefs);
        self.refresh_icon_for_state();
        self.rebuild_menu();
    }

    /// Ask for a Claude Code config folder and start tracking its login.
    fn add_account(&self) {
        let mtm = self.mtm();
        let app = NSApplication::sharedApplication(mtm);
        // A menu-bar-only app isn't frontmost, so the panel would open behind others.
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseDirectories(true);
        panel.setCanChooseFiles(false);
        panel.setAllowsMultipleSelection(false);
        panel.setShowsHiddenFiles(true);
        panel.setTreatsFilePackagesAsDirectories(true);
        panel.setPrompt(Some(&NSString::from_str("Add Account")));
        panel.setMessage(Some(&NSString::from_str(
            "Choose a Claude Code config folder \u{2014} the directory you set as CLAUDE_CONFIG_DIR.",
        )));
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        panel.setDirectoryURL(Some(&NSURL::fileURLWithPath(&NSString::from_str(&home))));

        // NSModalResponseOK
        if panel.runModal() != 1 {
            return;
        }
        // Claude Code hashes the NFC form of the path; NSURL can hand back decomposed
        // (NFD) characters, which would hash to a different Keychain entry.
        let Some(dir) = panel.URL().and_then(|u| u.path()).and_then(|p| {
            accounts::normalize_dir(&p.precomposedStringWithCanonicalMapping().to_string())
        }) else {
            return;
        };

        let mut state = self.ivars().state.borrow_mut();
        // `~/.claude` is the default account, unless someone ran Claude Code with
        // CLAUDE_CONFIG_DIR set to it explicitly: that stores a separate, hashed login.
        if accounts::is_default_dir(&dir)
            && keychain::read_credentials(&keychain::service_name(Some(&dir))).is_none()
        {
            state.push_log(format!(
                "{} {} is the default config folder, already shown",
                timestamp(),
                accounts::display_path(&dir)
            ));
            drop(state);
            self.rebuild_menu();
            return;
        }
        let mut dirs = state.extra_config_dirs();
        if dirs.contains(&dir) {
            drop(state);
            return;
        }
        dirs.push(dir.clone());
        let existing = std::mem::take(&mut state.accounts);
        state.accounts = build_accounts(&dirs, existing);
        let added = state.accounts.last().map(|a| a.id.clone());
        if let Some(id) = added {
            let found = keychain::read_credentials(&id.service).is_some();
            state.push_log(format!(
                "{} Added account {} ({}){}",
                timestamp(),
                id.label,
                id.location(),
                if found {
                    String::new()
                } else {
                    format!(
                        " \u{2014} no login found in Keychain entry \"{}\". Run `claude login` \
                         with CLAUDE_CONFIG_DIR set to exactly this path (no trailing slash, \
                         no symlinks).",
                        id.service
                    )
                }
            ));
        }
        let prefs = state.to_preferences();
        drop(state);
        save_preferences(&prefs);
        self.refresh_icon_for_state();
        self.rebuild_menu();
        self.fetch_and_update(FetchScope::Catchup);
    }

    /// Stop tracking the extra config dir at `index` (an index into the extra dirs, not
    /// the full account list).
    fn remove_account(&self, index: usize) {
        let mut state = self.ivars().state.borrow_mut();
        let mut dirs = state.extra_config_dirs();
        if index >= dirs.len() {
            return;
        }
        let removed = dirs.remove(index);
        let existing = std::mem::take(&mut state.accounts);
        state.accounts = build_accounts(&dirs, existing);
        state.push_log(format!(
            "{} Removed account {}",
            timestamp(),
            accounts::display_path(&removed)
        ));
        let prefs = state.to_preferences();
        drop(state);
        save_preferences(&prefs);
        self.reschedule_rate_limit_timers();
        self.refresh_icon_for_state();
        self.rebuild_menu();
    }

    /// Redraw the icon in whichever mode the polling switch implies.
    fn refresh_icon_for_state(&self) {
        let polling = self.ivars().state.borrow().polling_enabled;
        self.refresh_icon(if polling {
            IconMode::Normal
        } else {
            IconMode::Paused
        });
    }

    /// Draw and set the status-item icon: one group of dials per visible account (see
    /// `Account::dials`), at the same width whether or not polling is paused.
    fn refresh_icon(&self, mode: IconMode) {
        let state = self.ivars().state.borrow();
        let groups = state.dial_groups();
        let visible = visible_accounts(&state.accounts);
        let now = Instant::now();
        let tooltip = if visible.len() > 1 {
            visible
                .iter()
                .map(|a| format!("{} \u{2014} {}", a.id.label, a.summary(now)))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            visible.first().map(|a| a.summary(now)).unwrap_or_default()
        };
        drop(state);

        let icon = match mode {
            IconMode::Normal => gauge::create_dial_groups_icon(groups, ICON_SIZE),
            IconMode::Paused => {
                let counts: Vec<usize> = groups.iter().map(|g| g.len()).collect();
                gauge::create_paused_icon(ICON_SIZE, gauge::groups_width_mult(&counts))
            }
        };
        self.set_icon(&icon, &tooltip);
    }

    fn set_icon(&self, icon: &NSImage, tooltip: &str) {
        let state = self.ivars().state.borrow();
        let mtm = state.mtm;
        if let Some(ref si) = state.status_item
            && let Some(button) = si.button(mtm)
        {
            button.setImage(Some(icon));
            button.setTitle(&NSString::from_str(""));
            button.setToolTip(Some(&NSString::from_str(tooltip)));
        }
    }

    /// Fetch usage for every account in `scope`. All network I/O runs on one background
    /// thread, accounts in turn; results come back to the main thread together.
    fn fetch_and_update(&self, scope: FetchScope) {
        if self.ivars().fetch_in_progress.get() {
            // A regular poll can wait for the next tick, but a catch-up (an account
            // just added, or a rate-limit pause just ended) shouldn't wait a full
            // interval.
            if scope == FetchScope::Catchup {
                self.ivars().catchup_pending.set(true);
            }
            return;
        }

        let now = Instant::now();
        let mut state = self.ivars().state.borrow_mut();
        let mut jobs: Vec<FetchJob> = Vec::new();
        for acct in state.accounts.iter_mut() {
            if !acct.is_due(scope, now) {
                continue;
            }
            acct.rate_limit_resume = None;
            acct.attempted = true;
            let token_valid = match acct.cached_token_expires {
                Some(expires) => now < expires,
                None => acct.cached_token.is_some(),
            };
            jobs.push(FetchJob {
                service: acct.id.service.clone(),
                cached_token: acct.cached_token.clone().filter(|_| token_valid),
                cached_fingerprint: acct.cached_creds_fingerprint.clone(),
            });
        }
        if jobs.is_empty() {
            return;
        }
        state.push_log(format!("{} Fetching usage data...", timestamp()));
        drop(state);

        self.ivars().fetch_in_progress.set(true);
        let handle = MainThreadHandle::new(self);
        std::thread::spawn(move || {
            // --- Background thread: Keychain reads and network I/O happen here ---
            // The Keychain is read every cycle so account switches and re-logins are
            // picked up before the cached token's expiry.
            let reports: Vec<FetchReport> = jobs.into_iter().map(run_fetch_job).collect();

            // --- Dispatch back to main thread for UI updates ---
            dispatch_main(move || {
                // SAFETY: dispatch_main runs on the main thread; AppDelegate is process-lived.
                let app = unsafe { handle.get() };
                app.apply_fetch_results(reports);
            });
        });
    }

    /// Fold a fetch cycle's results into each account, then redraw and check alerts.
    fn apply_fetch_results(&self, reports: Vec<FetchReport>) {
        let mut state = self.ivars().state.borrow_mut();
        let now = Instant::now();
        let mut logs: Vec<String> = Vec::new();

        // Record which accounts have a login first: that decides which accounts are
        // shown, and so whether this cycle's log lines need account names.
        let mut updates = Vec::new();
        for report in reports {
            // The account may have been removed while the fetch was in flight.
            let Some(acct) = state
                .accounts
                .iter_mut()
                .find(|a| a.id.service == report.service)
            else {
                continue;
            };
            let had_credentials = acct.has_credentials;
            acct.has_credentials = report.fingerprint.is_some();
            let keychain_changed =
                report.fingerprint.is_some() && acct.cached_creds_fingerprint != report.fingerprint;
            if keychain_changed {
                // A new login may be a different account, or the first one in a
                // folder added before it had a login.
                acct.id.refresh_label();
            }
            if keychain_changed || report.fingerprint.is_none() {
                acct.cached_token = None;
                acct.cached_token_expires = None;
                acct.cached_creds_fingerprint = report.fingerprint;
            }
            updates.push((
                report.service,
                had_credentials,
                keychain_changed,
                report.outcome,
            ));
        }
        let multiple = shows_account_names(&state.accounts);

        for (service, had_credentials, keychain_changed, outcome) in updates {
            let Some(acct) = state.accounts.iter_mut().find(|a| a.id.service == service) else {
                continue;
            };
            let tag = account_tag(multiple, &acct.id.label);
            if keychain_changed {
                logs.push(format!(
                    "{} {}Keychain credentials changed, invalidating token cache",
                    timestamp(),
                    tag
                ));
            }

            let result = match outcome {
                FetchOutcome::NoCredentials => {
                    acct.errored = true;
                    // Log only when the login disappears, not on every poll: a
                    // logged-out default account stays hidden and would spam the log.
                    if had_credentials {
                        logs.push(format!(
                            "{} [ERROR] {}No credentials found in Keychain entry \"{}\"",
                            timestamp(),
                            tag,
                            acct.id.service
                        ));
                    }
                    continue;
                }
                FetchOutcome::NoToken => {
                    acct.errored = true;
                    logs.push(format!("{} [ERROR] {}No access token", timestamp(), tag));
                    continue;
                }
                FetchOutcome::Fetched { new_token, result } => {
                    if let Some((token, expires_in)) = new_token {
                        acct.cached_token = Some(token);
                        // An unknown lifetime clears any old expiry, so the token
                        // isn't treated as already expired on every poll.
                        acct.cached_token_expires = expires_in.map(|secs| {
                            now + std::time::Duration::from_secs(secs.saturating_sub(60))
                        });
                    }
                    result
                }
            };

            match result {
                FetchResult::Ok(data) => {
                    let windows = api::parse_usage(&data);
                    acct.last_credits = api::parse_credits(&data);
                    acct.last_primary = windows
                        .iter()
                        .find(|w| w.label == "5h")
                        .cloned()
                        .or_else(|| windows.first().cloned());
                    logs.push(format!(
                        "{} {}Got {} usage windows",
                        timestamp(),
                        tag,
                        windows.len()
                    ));
                    acct.last_windows = windows;
                    acct.errored = false;
                    acct.rate_limit_backoff = 0;
                }
                FetchResult::RateLimited(retry_after) => {
                    acct.rate_limit_backoff += 1;
                    let pause = rate_limit_pause(retry_after, acct.rate_limit_backoff);
                    acct.rate_limit_resume = Some(now + std::time::Duration::from_secs(pause));
                    logs.push(format!(
                        "{} {}Pausing polling for {}s due to rate limit (attempt {})",
                        timestamp(),
                        tag,
                        pause,
                        acct.rate_limit_backoff
                    ));
                }
                FetchResult::AuthError => {
                    acct.cached_token = None;
                    acct.cached_token_expires = None;
                    acct.errored = true;
                    logs.push(format!(
                        "{} [WARN] {}Auth error, will retry",
                        timestamp(),
                        tag
                    ));
                }
                FetchResult::Error(e) => {
                    acct.cached_token = None;
                    acct.cached_token_expires = None;
                    acct.errored = true;
                    logs.push(format!("{} [ERROR] {}{}", timestamp(), tag, e));
                }
            }
        }
        for line in logs {
            state.push_log(line);
        }
        drop(state);
        self.ivars().fetch_in_progress.set(false);

        self.reschedule_rate_limit_timers();
        self.refresh_icon_for_state();
        self.check_and_fire_alert();
        self.rebuild_menu();

        if self.ivars().catchup_pending.replace(false) {
            self.fetch_and_update(FetchScope::Catchup);
        }
    }

    /// Point the resume timer at the earliest per-account rate-limit expiry, and keep
    /// the menu countdown ticking while any account is paused.
    fn reschedule_rate_limit_timers(&self) {
        let mut state = self.ivars().state.borrow_mut();
        let now = Instant::now();
        let earliest = state
            .accounts
            .iter()
            .filter_map(|a| a.rate_limit_resume)
            .filter(|&r| r > now)
            .min();

        if let Some(ref t) = state.rate_limit_timer {
            t.invalidate();
        }
        state.rate_limit_timer = None;
        let Some(resume_at) = earliest else {
            if let Some(ref t) = state.rate_limit_countdown_timer {
                t.invalidate();
            }
            state.rate_limit_countdown_timer = None;
            return;
        };

        let delay = resume_at
            .saturating_duration_since(now)
            .as_secs_f64()
            .max(1.0);
        unsafe {
            let this: Retained<NSObject> = Retained::into_super(self.retain());
            state.rate_limit_timer = Some(
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    delay,
                    &this,
                    sel!(rateLimitResume:),
                    None,
                    false,
                ),
            );
            if state.rate_limit_countdown_timer.is_none() {
                let this2: Retained<NSObject> = Retained::into_super(self.retain());
                state.rate_limit_countdown_timer = Some(
                    NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                        10.0,
                        &this2,
                        sel!(rateLimitCountdown:),
                        None,
                        true,
                    ),
                );
            }
        }
    }

    /// Lift every account's rate-limit pause (a manual refresh overrides the backoff).
    fn clear_rate_limit(&self) {
        let mut state = self.ivars().state.borrow_mut();
        for acct in state.accounts.iter_mut() {
            acct.rate_limit_resume = None;
            acct.rate_limit_backoff = 0;
        }
        drop(state);
        self.reschedule_rate_limit_timers();
    }

    fn rebuild_menu(&self) {
        let state = self.ivars().state.borrow();
        let Some(ref menu) = state.menu else { return };
        let mtm = state.mtm;

        {
            menu.removeAllItems();
            let mono = NSFont::fontWithName_size(&NSString::from_str("Menlo"), 12.0)
                .unwrap_or_else(|| NSFont::systemFontOfSize(12.0));
            let mono_small = NSFont::fontWithName_size(&NSString::from_str("Menlo"), 11.0)
                .unwrap_or_else(|| NSFont::systemFontOfSize(11.0));

            let visible = visible_accounts(&state.accounts);
            let multiple = visible.len() > 1;
            let header_font = NSFont::boldSystemFontOfSize(12.0);
            for acct in visible {
                if multiple {
                    menu.addItem(&styled_item(&acct.id.label, &header_font, None, mtm));
                }
                add_account_items(menu, acct, &mono, &mono_small, mtm);
            }

            // Actions
            let this: Retained<NSObject> = Retained::into_super(self.retain());

            menu.addItem(&action_item("Refresh Now", sel!(refresh:), &this, mtm));

            let polling_label = if state.polling_enabled {
                "Polling: On"
            } else {
                "Polling: Off"
            };
            menu.addItem(&action_item(
                polling_label,
                sel!(togglePolling:),
                &this,
                mtm,
            ));

            let show_both_label = if state.show_both_windows {
                "Show Both Windows: On"
            } else {
                "Show Both Windows: Off"
            };
            menu.addItem(&action_item(
                show_both_label,
                sel!(toggleShowBoth:),
                &this,
                mtm,
            ));

            let show_credits_label = if state.show_credits {
                "Show Credits Dial: On"
            } else {
                "Show Credits Dial: Off"
            };
            menu.addItem(&action_item(
                show_credits_label,
                sel!(toggleShowCredits:),
                &this,
                mtm,
            ));

            let show_fable_label = if state.show_fable {
                "Show Fable Dial: On"
            } else {
                "Show Fable Dial: Off"
            };
            menu.addItem(&action_item(
                show_fable_label,
                sel!(toggleShowFable:),
                &this,
                mtm,
            ));

            menu.addItem(&accounts_item(&state.accounts, &this, mtm));

            // Interval submenu
            let interval_item = NSMenuItem::new(mtm);
            interval_item.setTitle(&NSString::from_str("Refresh Interval"));
            let interval_menu = NSMenu::new(mtm);
            let selectors = [
                sel!(setInterval60:),
                sel!(setInterval120:),
                sel!(setInterval300:),
                sel!(setInterval600:),
            ];
            for (i, &secs) in POLL_INTERVAL_OPTIONS.iter().enumerate() {
                let label = if secs < 60 {
                    format!("{secs}s")
                } else {
                    format!("{}m", secs / 60)
                };
                let opt = action_item(&label, selectors[i], &this, mtm);
                if secs as f64 == state.poll_interval {
                    opt.setState(1); // checkmark
                }
                interval_menu.addItem(&opt);
            }
            interval_item.setSubmenu(Some(&interval_menu));
            menu.addItem(&interval_item);

            menu.addItem(&alert_threshold_item(
                "5h Alert Threshold",
                &[
                    sel!(setAlert75:),
                    sel!(setAlert80:),
                    sel!(setAlert85:),
                    sel!(setAlert90:),
                    sel!(setAlert95:),
                    sel!(setAlert100:),
                ],
                state.alert_threshold,
                &this,
                mtm,
            ));

            menu.addItem(&alert_threshold_item(
                "7d Alert Threshold",
                &[
                    sel!(setAlert7d75:),
                    sel!(setAlert7d80:),
                    sel!(setAlert7d85:),
                    sel!(setAlert7d90:),
                    sel!(setAlert7d95:),
                    sel!(setAlert7d100:),
                ],
                state.alert_threshold_7d,
                &this,
                mtm,
            ));

            menu.addItem(&alert_threshold_item(
                "Credits Alert Threshold",
                &[
                    sel!(setAlertCredits75:),
                    sel!(setAlertCredits80:),
                    sel!(setAlertCredits85:),
                    sel!(setAlertCredits90:),
                    sel!(setAlertCredits95:),
                    sel!(setAlertCredits100:),
                ],
                state.alert_threshold_credits,
                &this,
                mtm,
            ));

            menu.addItem(&alert_threshold_item(
                "Fable Alert Threshold",
                &[
                    sel!(setAlertFable75:),
                    sel!(setAlertFable80:),
                    sel!(setAlertFable85:),
                    sel!(setAlertFable90:),
                    sel!(setAlertFable95:),
                    sel!(setAlertFable100:),
                ],
                state.alert_threshold_fable,
                &this,
                mtm,
            ));

            // Login item toggle
            let login_label = if launch_agent::is_enabled() {
                "Start at Login: On"
            } else {
                "Start at Login: Off"
            };
            menu.addItem(&action_item(
                login_label,
                sel!(toggleLoginItem:),
                &this,
                mtm,
            ));

            menu.addItem(&NSMenuItem::separatorItem(mtm));

            // Logs submenu
            let logs_item = NSMenuItem::new(mtm);
            logs_item.setTitle(&NSString::from_str("Recent Logs"));
            let logs_menu = NSMenu::new(mtm);
            logs_menu.setAutoenablesItems(false);
            let log_font = NSFont::fontWithName_size(&NSString::from_str("Menlo"), 10.0)
                .unwrap_or_else(|| NSFont::systemFontOfSize(10.0));
            if state.log_buffer.is_empty() {
                logs_menu.addItem(&styled_item(
                    "(no logs yet)",
                    &log_font,
                    Some(&NSColor::secondaryLabelColor()),
                    mtm,
                ));
            } else {
                let start = state.log_buffer.len().saturating_sub(10);
                for line in &state.log_buffer[start..] {
                    let display = if line.len() > 100 {
                        format!("{}...", &line[..97])
                    } else {
                        line.clone()
                    };
                    logs_menu.addItem(&styled_item(&display, &log_font, None, mtm));
                }
            }
            logs_item.setSubmenu(Some(&logs_menu));
            menu.addItem(&logs_item);

            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&styled_item(
                &format!("Version {}", env!("CARGO_PKG_VERSION")),
                &mono_small,
                Some(&NSColor::secondaryLabelColor()),
                mtm,
            ));
            menu.addItem(&styled_item(
                "© Harbr Group Limited 2026. All rights reserved.",
                &mono_small,
                Some(&NSColor::secondaryLabelColor()),
                mtm,
            ));
            menu.addItem(&action_item("Quit", sel!(quit:), &this, mtm));

            // Logo banner — inserted at position 0 after all items are added
            // so we can read the menu's computed width and size the logo to match.
            let logo_bytes = include_bytes!("../logo.png");
            let data = NSData::from_vec(logo_bytes.to_vec());
            if let Some(logo_img) = NSImage::initWithData(NSImage::alloc(), &data) {
                let original_w = logo_img.size().width;
                let original_h = logo_img.size().height;

                let menu_w = menu.size().width;
                let target_w = menu_w - 18.0;
                let target_h = target_w * original_h / original_w;
                logo_img.setSize(NSSize::new(target_w, target_h));

                let image_view = NSImageView::imageViewWithImage(&logo_img, mtm);
                let padding = 9.0; // match standard NSMenuItem left padding
                image_view.setFrame(objc2_foundation::NSRect::new(
                    NSPoint::new(padding, 0.0),
                    NSSize::new(target_w, target_h),
                ));
                let container_w = target_w + padding * 2.0;
                let container = {
                    let v = NSView::initWithFrame(
                        mtm.alloc(),
                        objc2_foundation::NSRect::new(
                            NSPoint::new(0.0, 0.0),
                            NSSize::new(container_w, target_h),
                        ),
                    );
                    v.addSubview(&image_view);
                    v
                };
                let logo_item = NSMenuItem::new(mtm);
                logo_item.setView(Some(&container));
                menu.insertItem_atIndex(&logo_item, 0);
                menu.insertItem_atIndex(&NSMenuItem::separatorItem(mtm), 1);
            }
        }
    }
}

fn styled_item(
    text: &str,
    font: &NSFont,
    color: Option<&NSColor>,
    mtm: MainThreadMarker,
) -> Retained<NSMenuItem> {
    let item = NSMenuItem::new(mtm);

    let (keys, actual_color) = unsafe {
        (
            [NSFontAttributeName, NSForegroundColorAttributeName],
            color
                .map(|c| c.retain())
                .unwrap_or_else(NSColor::labelColor),
        )
    };
    let vals: [Retained<AnyObject>; 2] = [
        Retained::into_super(font.retain()).into(),
        Retained::into_super(actual_color).into(),
    ];
    let attrs = NSDictionary::from_retained_objects(&keys, &vals);
    let ns_str = NSString::from_str(text);
    let attr_str = unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &ns_str,
            Some(&attrs),
        )
    };
    item.setAttributedTitle(Some(&attr_str));
    item.setEnabled(true);
    item
}

/// Render one account's dropdown section: any rate-limit banner or error, then each
/// usage window with its reset countdown, with credits under the 7d window.
fn add_account_items(
    menu: &NSMenu,
    acct: &Account,
    mono: &NSFont,
    mono_small: &NSFont,
    mtm: MainThreadMarker,
) {
    if let Some(resume_at) = acct.rate_limit_resume {
        let remaining = resume_at
            .saturating_duration_since(Instant::now())
            .as_secs();
        if remaining > 0 {
            let (mins, secs) = (remaining / 60, remaining % 60);
            menu.addItem(&styled_item(
                &format!(
                    "\u{26a0}\u{fe0f}  Rate limited \u{2014} polling paused ({mins}m {secs}s)"
                ),
                mono,
                Some(&NSColor::systemOrangeColor()),
                mtm,
            ));
        }
    }

    if acct.last_windows.is_empty() {
        let (text, color) = if !acct.has_credentials {
            (
                " No login found \u{2014} run `claude login`".to_string(),
                NSColor::systemOrangeColor(),
            )
        } else if acct.errored {
            (
                " Couldn't load usage \u{2014} see Recent Logs".to_string(),
                NSColor::systemOrangeColor(),
            )
        } else {
            ("Loading...".to_string(), NSColor::secondaryLabelColor())
        };
        menu.addItem(&styled_item(&text, mono, Some(&color), mtm));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        return;
    }

    let has_7d = acct.last_windows.iter().any(|w| w.label == "7d");
    for w in &acct.last_windows {
        let pct = (w.utilization * 100.0) as i32;
        let reset = api::format_reset_time(w.resets_at.as_deref());

        let label_text = format!(" {}: {}%  ", w.label, pct);
        let line = gradient_bar_item(&label_text, w.utilization, 20, mono, mtm);
        line.setImage(Some(&gauge::create_gauge_icon(w.utilization, None, 16.0)));
        menu.addItem(&line);

        menu.addItem(&styled_item(
            &format!("       Resets in: {}", reset),
            mono_small,
            None,
            mtm,
        ));
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        // Credits sit directly under the weekly window they top up.
        if w.label == "7d"
            && let Some(ref c) = acct.last_credits
        {
            add_credits_items(menu, c, mono, mono_small, mtm);
        }
    }
    // No weekly window to anchor to — fall back to the end of the list.
    if !has_7d && let Some(ref c) = acct.last_credits {
        add_credits_items(menu, c, mono, mono_small, mtm);
    }
}

/// The Accounts submenu: the default login, each extra config dir with a Remove
/// action, and an entry to add another config dir.
fn accounts_item(
    accounts: &[Account],
    target: &NSObject,
    mtm: MainThreadMarker,
) -> Retained<NSMenuItem> {
    let item = NSMenuItem::new(mtm);
    item.setTitle(&NSString::from_str("Accounts"));
    let submenu = NSMenu::new(mtm);
    submenu.setAutoenablesItems(false);

    let mut extra_index: isize = 0;
    for acct in accounts {
        let title = format!("{} ({})", acct.id.label, acct.id.location());
        let row = NSMenuItem::new(mtm);
        row.setTitle(&NSString::from_str(&title));
        if acct.id.config_dir.is_some() {
            let row_menu = NSMenu::new(mtm);
            let remove = action_item("Remove", sel!(removeAccount:), target, mtm);
            remove.setTag(extra_index);
            row_menu.addItem(&remove);
            row.setSubmenu(Some(&row_menu));
            extra_index += 1;
        } else {
            // The default login can't be removed; it hides itself when absent.
            row.setEnabled(false);
        }
        submenu.addItem(&row);
    }

    submenu.addItem(&NSMenuItem::separatorItem(mtm));
    submenu.addItem(&action_item(
        "Add Claude Config Folder\u{2026}",
        sel!(addAccount:),
        target,
        mtm,
    ));
    item.setSubmenu(Some(&submenu));
    item
}

/// Build an alert-threshold submenu from `ALERT_THRESHOLD_OPTIONS`, ticking whichever
/// option matches `current`. `selectors` must be in the same order as the options.
fn alert_threshold_item(
    title: &str,
    selectors: &[Sel],
    current: f64,
    target: &NSObject,
    mtm: MainThreadMarker,
) -> Retained<NSMenuItem> {
    let item = NSMenuItem::new(mtm);
    item.setTitle(&NSString::from_str(title));
    let submenu = NSMenu::new(mtm);
    for (&pct, &sel) in ALERT_THRESHOLD_OPTIONS.iter().zip(selectors) {
        let label = if pct >= 100 {
            "Off".to_string()
        } else {
            format!("{}%", pct)
        };
        let opt = action_item(&label, sel, target, mtm);
        let threshold_val = if pct >= 100 { 1.01 } else { pct as f64 / 100.0 };
        if (threshold_val - current).abs() < 0.001 {
            opt.setState(1); // checkmark
        }
        submenu.addItem(&opt);
    }
    item.setSubmenu(Some(&submenu));
    item
}

/// Render the usage-credits rows: a gauge + bar line, then the remaining balance.
fn add_credits_items(
    menu: &NSMenu,
    credits: &Credits,
    font: &NSFont,
    small_font: &NSFont,
    mtm: MainThreadMarker,
) {
    if !credits.enabled {
        menu.addItem(&styled_item(
            " Credits: off",
            font,
            Some(&NSColor::secondaryLabelColor()),
            mtm,
        ));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        return;
    }

    let pct = (credits.utilization * 100.0) as i32;
    let line = gradient_bar_item(
        &format!(" Credits: {pct}%  "),
        credits.utilization,
        20,
        font,
        mtm,
    );
    line.setImage(Some(&gauge::create_gauge_icon(
        credits.utilization,
        None,
        16.0,
    )));
    menu.addItem(&line);

    let money = |minor| api::format_money(minor, &credits.currency, credits.exponent);
    menu.addItem(&styled_item(
        &format!(
            "       {} left of {}",
            money(credits.remaining_minor()),
            money(credits.limit_minor)
        ),
        small_font,
        None,
        mtm,
    ));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
}

fn gradient_bar_item(
    label: &str,
    utilization: f64,
    width: usize,
    font: &NSFont,
    mtm: MainThreadMarker,
) -> Retained<NSMenuItem> {
    let item = NSMenuItem::new(mtm);
    let filled = ((utilization * width as f64) as usize).min(width);

    unsafe {
        // Label portion in default color
        let label_keys = [NSFontAttributeName, NSForegroundColorAttributeName];
        let label_vals: [Retained<AnyObject>; 2] = [
            Retained::into_super(font.retain()).into(),
            Retained::into_super(NSColor::labelColor()).into(),
        ];
        let label_attrs = NSDictionary::from_retained_objects(&label_keys, &label_vals);
        let result = NSMutableAttributedString::initWithString_attributes(
            NSMutableAttributedString::alloc(),
            &NSString::from_str(label),
            Some(&label_attrs),
        );

        // Each bar segment colored by its position
        let filled_char = "\u{25b0}";
        let empty_char = "\u{25b1}";
        for i in 0..width {
            let position = (i as f64 + 0.5) / width as f64;
            let (ch, color) = if i < filled {
                (filled_char, gauge::position_color(position))
            } else {
                (empty_char, gauge::position_color_muted(position))
            };
            let seg_keys = [NSFontAttributeName, NSForegroundColorAttributeName];
            let seg_vals: [Retained<AnyObject>; 2] = [
                Retained::into_super(font.retain()).into(),
                Retained::into_super(color).into(),
            ];
            let seg_attrs = NSDictionary::from_retained_objects(&seg_keys, &seg_vals);
            let seg = NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &NSString::from_str(ch),
                Some(&seg_attrs),
            );
            result.appendAttributedString(&seg);
        }

        item.setAttributedTitle(Some(&result));
    }
    item.setEnabled(true);
    item
}

fn action_item(
    title: &str,
    action: Sel,
    target: &NSObject,
    mtm: MainThreadMarker,
) -> Retained<NSMenuItem> {
    let item = NSMenuItem::new(mtm);
    item.setTitle(&NSString::from_str(title));
    unsafe {
        item.setAction(Some(action));
        item.setTarget(Some(target));
    }
    item
}

fn save_preferences(prefs: &Preferences) {
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults.setDouble_forKey(prefs.poll_interval, &NSString::from_str("poll_interval"));
    defaults.setDouble_forKey(
        prefs.alert_threshold,
        &NSString::from_str("alert_threshold"),
    );
    defaults.setDouble_forKey(
        prefs.alert_threshold_7d,
        &NSString::from_str("alert_threshold_7d"),
    );
    defaults.setDouble_forKey(
        prefs.alert_threshold_credits,
        &NSString::from_str("alert_threshold_credits"),
    );
    defaults.setDouble_forKey(
        prefs.alert_threshold_fable,
        &NSString::from_str("alert_threshold_fable"),
    );
    defaults.setBool_forKey(
        prefs.polling_enabled,
        &NSString::from_str("polling_enabled"),
    );
    defaults.setBool_forKey(
        prefs.show_both_windows,
        &NSString::from_str("show_both_windows"),
    );
    defaults.setBool_forKey(prefs.show_credits, &NSString::from_str("show_credits"));
    defaults.setBool_forKey(prefs.show_fable, &NSString::from_str("show_fable"));
    let dirs = NSString::from_str(&accounts::join_dirs(&prefs.extra_config_dirs));
    // SAFETY: an NSString is a valid property-list object for NSUserDefaults.
    unsafe {
        defaults.setObject_forKey(Some(&dirs), &NSString::from_str("extra_config_dirs"));
    }
}

fn load_preferences() -> Preferences {
    let defaults = NSUserDefaults::standardUserDefaults();

    // doubleForKey returns 0.0 when unset — treat that as "use the default".
    let double_pref = |key: &str, default: f64| {
        let v = defaults.doubleForKey(&NSString::from_str(key));
        if v > 0.0 { v } else { default }
    };
    // boolForKey returns false when unset, so probe for the key before trusting it.
    let bool_pref = |key: &str, default: bool| {
        if defaults.objectForKey(&NSString::from_str(key)).is_some() {
            defaults.boolForKey(&NSString::from_str(key))
        } else {
            default
        }
    };

    Preferences {
        poll_interval: double_pref("poll_interval", POLL_INTERVAL_DEFAULT),
        alert_threshold: double_pref("alert_threshold", ALERT_THRESHOLD_DEFAULT),
        alert_threshold_7d: double_pref("alert_threshold_7d", ALERT_THRESHOLD_7D_DEFAULT),
        alert_threshold_credits: double_pref(
            "alert_threshold_credits",
            ALERT_THRESHOLD_CREDITS_DEFAULT,
        ),
        alert_threshold_fable: double_pref("alert_threshold_fable", ALERT_THRESHOLD_FABLE_DEFAULT),
        polling_enabled: bool_pref("polling_enabled", true),
        show_both_windows: bool_pref("show_both_windows", SHOW_BOTH_WINDOWS_DEFAULT),
        show_credits: bool_pref("show_credits", SHOW_CREDITS_DEFAULT),
        show_fable: bool_pref("show_fable", SHOW_FABLE_DEFAULT),
        extra_config_dirs: defaults
            .stringForKey(&NSString::from_str("extra_config_dirs"))
            .map(|s| accounts::parse_dirs(&s.to_string()))
            .unwrap_or_default(),
    }
}

fn timestamp() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// Identity fingerprint for a keychain credential entry. Changes whenever
/// the user logs in again (refreshToken rotates per login) or switches accounts.
fn creds_fingerprint(creds: &serde_json::Value) -> String {
    let refresh = creds
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let expires = creds.get("expiresAt").and_then(|v| v.as_u64()).unwrap_or(0);
    format!("{refresh}|{expires}")
}

pub fn run() {
    let mtm = MainThreadMarker::new().expect("Must run on main thread");

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let delegate = AppDelegate::new(mtm);
    // Keep delegate alive and set as app delegate via runtime
    let delegate_ptr: *const AppDelegate = &*delegate;
    unsafe {
        let _: () = msg_send![&*app, setDelegate: delegate_ptr];
    }

    // Keep delegate retained for lifetime of app
    std::mem::forget(delegate);

    app.run();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(label: &'static str, utilization: f64) -> UsageWindow {
        UsageWindow {
            key: label.to_lowercase(),
            label: label.to_string(),
            utilization,
            resets_at: None,
        }
    }

    fn fable(utilization: f64) -> UsageWindow {
        UsageWindow {
            key: api::FABLE_KEY.to_string(),
            label: "Fable".to_string(),
            utilization,
            resets_at: None,
        }
    }

    fn account(config_dir: Option<&str>) -> Account {
        Account::new(AccountId {
            config_dir: config_dir.map(String::from),
            service: crate::keychain::service_name(config_dir),
            label: config_dir.unwrap_or("Default").to_string(),
        })
    }

    fn with_usage(mut a: Account, windows: Vec<UsageWindow>) -> Account {
        a.last_primary = windows.iter().find(|w| w.label == "5h").cloned();
        a.last_windows = windows;
        a
    }

    const ALL_DIALS: DialPrefs = DialPrefs {
        show_both_windows: true,
        show_fable: true,
        show_credits: true,
    };
    const NO_EXTRA_DIALS: DialPrefs = DialPrefs {
        show_both_windows: false,
        show_fable: false,
        show_credits: false,
    };

    fn spec(primary: f64, secondary: Option<f64>) -> gauge::GaugeSpec {
        gauge::GaugeSpec { primary, secondary }
    }

    #[test]
    fn test_gauge_specs_default_is_5h_with_7d_underlay() {
        let a = with_usage(
            account(None),
            vec![window("5h", 0.1), window("7d", 0.3), fable(0.5)],
        );
        assert_eq!(a.gauge_specs(NO_EXTRA_DIALS), vec![spec(0.1, Some(0.3))]);
    }

    #[test]
    fn test_gauge_specs_all_dials_in_order() {
        let mut a = with_usage(
            account(None),
            vec![window("5h", 0.1), window("7d", 0.3), fable(0.5)],
        );
        a.last_credits = Some(credits(0.7, 7, 10));
        assert_eq!(
            a.gauge_specs(ALL_DIALS),
            vec![
                spec(0.1, None),
                spec(0.3, None),
                spec(0.5, None),
                spec(0.7, None)
            ]
        );
    }

    #[test]
    fn test_gauge_specs_fable_dial_omitted_when_api_has_no_fable_limit() {
        let a = with_usage(account(None), vec![window("5h", 0.1)]);
        let prefs = DialPrefs {
            show_fable: true,
            ..NO_EXTRA_DIALS
        };
        assert_eq!(a.gauge_specs(prefs), vec![spec(0.1, None)]);
    }

    #[test]
    fn test_dials_status_only_without_data() {
        let now = Instant::now();
        let mut a = account(None);
        a.errored = true;
        assert_eq!(a.dials(ALL_DIALS, now), vec![gauge::Dial::Error]);
        a.rate_limit_resume = Some(now + std::time::Duration::from_secs(60));
        assert_eq!(a.dials(ALL_DIALS, now), vec![gauge::Dial::Paused]);

        // With data, a failing account keeps showing its last known usage.
        let a = with_usage(a, vec![window("5h", 0.2)]);
        assert_eq!(
            a.dials(NO_EXTRA_DIALS, now),
            vec![gauge::Dial::Gauge(spec(0.2, None))]
        );
    }

    #[test]
    fn test_visible_accounts_hides_logged_out_default_only_alongside_others() {
        let mut default = account(None);
        default.has_credentials = false;
        let solo = vec![default];
        assert_eq!(visible_accounts(&solo).len(), 1);

        let mut default = account(None);
        default.has_credentials = false;
        let both = vec![default, account(Some("/x/.claude-work"))];
        let visible = visible_accounts(&both);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id.config_dir.as_deref(), Some("/x/.claude-work"));
    }

    #[test]
    fn test_build_accounts_keeps_existing_state_and_order() {
        let mut work = account(Some("/x/.claude-work"));
        work.alert_fired = true;
        let existing = vec![account(None), work];
        let dirs = vec!["/x/.claude-home".to_string(), "/x/.claude-work".to_string()];
        let accounts = build_accounts(&dirs, existing);
        let order: Vec<Option<&str>> = accounts
            .iter()
            .map(|a| a.id.config_dir.as_deref())
            .collect();
        assert_eq!(
            order,
            [None, Some("/x/.claude-home"), Some("/x/.claude-work")]
        );
        assert!(accounts[2].alert_fired, "state carried over");
        assert!(!accounts[1].alert_fired);
    }

    #[test]
    fn test_gauge_specs_fable_not_drawn_twice_when_primary_is_fable() {
        let mut a = account(None);
        a.last_windows = vec![fable(0.4)];
        a.last_primary = Some(fable(0.4));
        assert_eq!(a.gauge_specs(ALL_DIALS), vec![spec(0.4, None)]);
    }

    #[test]
    fn test_is_due_by_scope() {
        let now = Instant::now();
        let mut a = account(None);
        assert!(a.is_due(FetchScope::Due, now));
        assert!(a.is_due(FetchScope::Catchup, now), "never fetched");

        a.attempted = true;
        assert!(a.is_due(FetchScope::Due, now));
        assert!(!a.is_due(FetchScope::Catchup, now), "fetched, not paused");

        a.rate_limit_resume = Some(now + std::time::Duration::from_secs(60));
        assert!(!a.is_due(FetchScope::Due, now));
        assert!(!a.is_due(FetchScope::Catchup, now));

        a.rate_limit_resume = Some(now - std::time::Duration::from_secs(1));
        assert!(a.is_due(FetchScope::Catchup, now), "pause ended");
    }

    #[test]
    fn test_summary_flags_stale_data() {
        let now = Instant::now();
        let mut a = with_usage(account(None), vec![window("5h", 0.2), window("7d", 0.5)]);
        assert_eq!(a.summary(now), "5h 20% \u{b7} 7d 50%");
        a.errored = true;
        assert!(
            a.summary(now)
                .ends_with("(last fetch failed, may be stale)")
        );
        a.rate_limit_resume = Some(now + std::time::Duration::from_secs(60));
        assert!(a.summary(now).ends_with("(rate limited, may be stale)"));

        let mut empty = account(None);
        assert_eq!(empty.summary(now), "loading");
        empty.has_credentials = false;
        assert_eq!(empty.summary(now), "no login");
    }

    #[test]
    fn test_shows_account_names_counts_only_visible_accounts() {
        assert!(!shows_account_names(&[account(None)]));

        let mut default = account(None);
        default.has_credentials = false;
        let hidden_default = vec![default, account(Some("/x/.claude-work"))];
        assert!(!shows_account_names(&hidden_default));

        let both = vec![account(None), account(Some("/x/.claude-work"))];
        assert!(shows_account_names(&both));
    }

    fn token(t: &str) -> Option<api::TokenResult> {
        Some(api::TokenResult {
            access_token: t.to_string(),
            expires_in_secs: Some(3600),
        })
    }

    /// Run `fetch_outcome` and report which token was used and whether it's new.
    fn outcome_token(
        cached: Option<&str>,
        cached_fp: Option<&str>,
        logged_in: bool,
        fp: Option<&str>,
    ) -> Option<(String, bool)> {
        let creds = serde_json::json!({});
        let used = std::cell::RefCell::new(String::new());
        let outcome = fetch_outcome(
            cached.map(String::from),
            cached_fp,
            logged_in.then_some(&creds),
            fp,
            |_| token("fresh"),
            |t| {
                *used.borrow_mut() = t.to_string();
                FetchResult::AuthError
            },
        );
        match outcome {
            FetchOutcome::Fetched { new_token, .. } => {
                Some((used.into_inner(), new_token.is_some()))
            }
            _ => None,
        }
    }

    #[test]
    fn test_fetch_outcome_token_choice() {
        // Same Keychain entry: reuse the cached token.
        assert_eq!(
            outcome_token(Some("cached"), Some("a"), true, Some("a")),
            Some(("cached".into(), false))
        );
        // Keychain entry changed: get a new token.
        assert_eq!(
            outcome_token(Some("cached"), Some("a"), true, Some("b")),
            Some(("fresh".into(), true))
        );
        // No (unexpired) cached token: get a new one.
        assert_eq!(
            outcome_token(None, Some("a"), true, Some("a")),
            Some(("fresh".into(), true))
        );
        // Logged out: fetch nothing, even with a valid cached token.
        assert!(matches!(
            fetch_outcome(
                Some("cached".into()),
                Some("a"),
                None,
                None,
                |_| token("fresh"),
                |_| panic!("must not fetch"),
            ),
            FetchOutcome::NoCredentials
        ));
        // Logged in but no token obtainable.
        assert!(matches!(
            fetch_outcome(
                None,
                None,
                Some(&serde_json::json!({})),
                Some("a"),
                |_| None,
                |_| panic!("must not fetch"),
            ),
            FetchOutcome::NoToken
        ));
    }

    #[test]
    fn test_rate_limit_pause() {
        assert_eq!(rate_limit_pause(30, 1), 30);
        assert_eq!(rate_limit_pause(10_000, 1), RATE_LIMIT_PAUSE_MAX);
        assert_eq!(rate_limit_pause(0, 1), 60);
        assert_eq!(rate_limit_pause(0, 2), 120);
        assert_eq!(rate_limit_pause(0, 3), 240);
        assert_eq!(rate_limit_pause(0, 50), RATE_LIMIT_PAUSE_MAX);
    }

    fn credits(utilization: f64, used_minor: i64, limit_minor: i64) -> Credits {
        Credits {
            enabled: true,
            utilization,
            used_minor,
            limit_minor,
            currency: "GBP".into(),
            exponent: 2,
        }
    }

    #[test]
    fn test_credits_alert_body() {
        assert_eq!(
            credits_alert_body(&credits(0.85, 25500, 30000)),
            "Usage credits at 85% of the monthly cap \u{2014} £45.00 left"
        );
    }

    #[test]
    fn test_credits_alert_body_fully_spent() {
        assert_eq!(
            credits_alert_body(&credits(1.0, 30000, 30000)),
            "Usage credits at 100% of the monthly cap \u{2014} £0.00 left"
        );
    }

    #[test]
    fn test_alert_decision_below_threshold_not_fired_is_none() {
        assert_eq!(alert_decision(0.50, 0.80, false), AlertDecision::None);
    }

    #[test]
    fn test_alert_decision_below_threshold_fired_resets() {
        assert_eq!(alert_decision(0.50, 0.80, true), AlertDecision::Reset);
    }

    #[test]
    fn test_alert_decision_at_threshold_not_fired_fires() {
        assert_eq!(alert_decision(0.80, 0.80, false), AlertDecision::Fire);
    }

    #[test]
    fn test_alert_decision_at_threshold_already_fired_is_none() {
        assert_eq!(alert_decision(0.80, 0.80, true), AlertDecision::None);
    }

    #[test]
    fn test_alert_decision_above_threshold_not_fired_fires() {
        assert_eq!(alert_decision(0.95, 0.80, false), AlertDecision::Fire);
    }

    #[test]
    fn test_alert_decision_above_threshold_already_fired_is_none() {
        assert_eq!(alert_decision(0.95, 0.80, true), AlertDecision::None);
    }

    #[test]
    fn test_alert_decision_disabled_threshold_is_always_none() {
        // threshold > 1.0 means alerts are off, regardless of util or fired state,
        // including at 100% utilization.
        let cases = [
            (0.0, false),
            (0.0, true),
            (0.50, false),
            (0.50, true),
            (1.0, false),
            (1.0, true),
        ];
        for (util, already_fired) in cases {
            assert_eq!(
                alert_decision(util, 1.01, already_fired),
                AlertDecision::None,
                "util={util} already_fired={already_fired}"
            );
        }
    }

    #[test]
    fn test_find_window_hit_returns_matching_window() {
        let windows = vec![window("5h", 0.42), window("7d", 0.77)];
        let found = find_window(&windows, "7d").expect("expected a match");
        assert_eq!(found.label, "7d");
        assert_eq!(found.utilization, 0.77);
    }

    #[test]
    fn test_find_window_miss_returns_none() {
        let windows = vec![window("5h", 0.42)];
        assert!(find_window(&windows, "7d").is_none());
    }

    #[test]
    fn test_find_window_empty_slice_returns_none() {
        let windows: Vec<UsageWindow> = Vec::new();
        assert!(find_window(&windows, "5h").is_none());
    }

    #[test]
    fn test_primary_is_seven_day_when_primary_fell_back_to_7d() {
        assert!(primary_is_seven_day(&Some(window("7d", 0.85))));
    }

    #[test]
    fn test_primary_is_seven_day_false_for_5h_primary() {
        assert!(!primary_is_seven_day(&Some(window("5h", 0.05))));
    }

    #[test]
    fn test_primary_is_seven_day_false_when_no_primary() {
        assert!(!primary_is_seven_day(&None));
    }

    #[test]
    fn test_alert_checks_includes_fable_on_its_own_slot() {
        let windows = vec![window("5h", 0.05), window("7d", 0.3), fable(0.9)];
        let checks = alert_checks(&Some(window("5h", 0.05)), &windows);
        let slots: Vec<AlertSlot> = checks.iter().map(|(_, s)| *s).collect();
        assert_eq!(
            slots,
            [AlertSlot::FiveHour, AlertSlot::SevenDay, AlertSlot::Fable]
        );
        assert_eq!(checks[2].0.utilization, 0.9);
    }

    #[test]
    fn test_alert_checks_primary_fallen_back_to_fable_checked_once() {
        let windows = vec![fable(0.9)];
        let checks = alert_checks(&Some(fable(0.9)), &windows);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].1, AlertSlot::Fable);
    }

    #[test]
    fn test_alert_checks_routes_5h_primary_and_7d_separately() {
        let windows = vec![window("5h", 0.05), window("7d", 0.85)];
        let checks = alert_checks(&Some(window("5h", 0.05)), &windows);
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].0.label, "5h");
        assert_eq!(checks[0].1, AlertSlot::FiveHour);
        assert_eq!(checks[1].0.label, "7d");
        assert_eq!(checks[1].1, AlertSlot::SevenDay);
    }

    // When the API omits the 5h window the primary falls back to 7d. That window must be
    // governed by the 7d threshold, and must be checked exactly once.
    #[test]
    fn test_alert_checks_primary_fallen_back_to_7d_uses_7d_slot_once() {
        let windows = vec![window("7d", 0.85), window("Opus", 0.10)];
        let checks = alert_checks(&Some(window("7d", 0.85)), &windows);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].0.label, "7d");
        assert_eq!(checks[0].1, AlertSlot::SevenDay);
    }

    #[test]
    fn test_alert_checks_primary_fallen_back_to_other_window_still_checks_7d() {
        let windows = vec![window("Opus", 0.10), window("7d", 0.85)];
        let checks = alert_checks(&Some(window("Opus", 0.10)), &windows);
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].1, AlertSlot::FiveHour);
        assert_eq!(checks[1].0.label, "7d");
        assert_eq!(checks[1].1, AlertSlot::SevenDay);
    }

    #[test]
    fn test_alert_checks_no_primary_still_checks_7d() {
        let windows = vec![window("7d", 0.85)];
        let checks = alert_checks(&None, &windows);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].1, AlertSlot::SevenDay);
    }

    #[test]
    fn test_alert_checks_empty_windows_no_primary_yields_nothing() {
        let checks = alert_checks(&None, &[]);
        assert!(checks.is_empty());
    }
}
