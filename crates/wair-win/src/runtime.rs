//! The app's core on Windows, wired together: the Bluetooth link, the connection manager, the
//! nearby logic and the BLE scan. The app gets one stream of [`AppEvent`]s.
//!
//! Wiring (as the C# app does it): link changes go to the manager; the manager's link and device
//! changes go to the nearby logic; a case opening goes back to the manager; a radio arriving or a
//! link coming up restarts the scan, which stops on its own when the radio goes off; a new default
//! sound output that is a linked pair takes the session (`DefaultOutputWatcher.cs`).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use wair_core::connection::{ConnectionManager, KnownDevice, ManagerEvent, Platform};
use wair_core::glance::{Glance, Glimpse};
use wair_core::nearby::{Nearby, NearbyEvent, NearbyHost, OfferState};
use wair_core::profile::Profile;
use wair_core::proximity::BlockCipher;
use wair_core::session::Timings;
use wair_core::settings::ProximityKeys;

use crate::aes::Aes128;
use crate::{audio, bluetooth};
use crate::ble::BleScanner;
use crate::default_output::DefaultOutputWatcher;
use crate::link::LinkEvent;
use crate::platform::WinPlatform;

#[derive(Debug)]
pub enum AppEvent<'a> {
    Manager(ManagerEvent<'a>),
    Nearby(NearbyEvent<'a>),
    /// Every proximity advert of a known model, read without keys (see [`Runtime::glance`]).
    Glimpse(&'a Glimpse),
}

/// Background work that must not run on the thread that raised it.
enum Chore {
    RestartScan,
    RefreshNearby,
}

/// How a user Connect ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connected {
    Yes,
    /// Cancelled, or another Connect of the pair is under way: nothing to tell the user.
    Quiet,
    /// No link or no attach within the budget.
    Failed,
    /// The link came up and closed again at once (issue #37: often an authentication failure
    /// that pairing again fixes).
    Dropped,
    /// The pair's link is down and the PC has no Bluetooth radio on.
    BluetoothOff,
}

// Windows can report a new audio link before or after the checked lid advert.
// Never treat a link already present at startup or an explicit Connect as an auto-link.
#[derive(Default)]
struct ManualLid {
    open: Option<Instant>,
    last_lid: Option<Instant>,
    consumed: bool,
    linked: bool,
    unsolicited: Option<Instant>,
}

enum Signal { Link(bool), Lid(bool) }

impl ManualLid {
    fn observe(&mut self, signal: Signal, now: Instant, requested: bool) -> bool {
        match signal {
            Signal::Link(false) => {
                self.linked = false;
                self.unsolicited = None;
            }
            Signal::Link(true) => {
                // Only a down-to-up transition can be an unsolicited connection.
                if !self.linked && !requested { self.unsolicited = Some(now); }
                self.linked = true;
            }
            Signal::Lid(true) => {
                // Closed cases can stop advertising before a close notification arrives.
                // Rearm after absence, never on a duplicate advertisement.
                if self.last_lid.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(45)) {
                    self.open = None;
                    self.consumed = false;
                }
                self.last_lid = Some(now);
                self.open.get_or_insert(now);
            }
            Signal::Lid(false) => { self.open = None; self.consumed = false; }
        }
        if requested { self.unsolicited = None; }
        let recent = |t| now.saturating_duration_since(t) < Duration::from_secs(5);
        if !self.consumed && self.open.is_some_and(recent) && self.unsolicited.is_some_and(recent) {
            // Consume this lid opening. A quick Windows reconnect must not loop.
            self.consumed = true;
            self.unsolicited = None;
            return true;
        }
        false
    }
}

/// User connects in progress; `epoch` moves on every link change and attach.
#[derive(Default)]
struct Connects {
    connecting: HashSet<u64>,
    lids: HashMap<u64, ManualLid>,
    dropping: HashSet<u64>,
    cancelled: HashSet<u64>,
    /// A lid opening or bud removal during an outstanding request.
    opened: HashSet<u64>,
    /// When the link of a pair being connected came up.
    came_up: HashMap<u64, Instant>,
    /// Pairs being connected whose link closed within [`DROP_WINDOW`] of coming up.
    dropped: HashSet<u64>,
    epoch: u64,
}

#[derive(Default)]
struct Parts {
    manager: OnceLock<Weak<ConnectionManager>>,
    nearby: OnceLock<Weak<Nearby>>,
    chores: Mutex<Option<Sender<Chore>>>,
    connects: Mutex<Connects>,
    moved: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// Link and attach budget, renewed once if the pair wakes during paging. Longer than one page
/// (about 13 s).
const LINK_WAIT: Duration = Duration::from_secs(15);
/// Windows is asked again when the link is not up this long after the first request.
const PAGE_RETRY_AFTER: Duration = Duration::from_secs(6);
/// A link that closes this soon after coming up during a Connect was dropped, not lost.
const DROP_WINDOW: Duration = Duration::from_secs(3);
/// A Connect right after a Disconnect waits this long for Windows to finish dropping the link.
const DISCONNECT_WAIT: Duration = Duration::from_secs(8);

impl Parts {
    fn manager(&self) -> Option<Arc<ConnectionManager>> { self.manager.get().and_then(Weak::upgrade) }
    fn nearby(&self) -> Option<Arc<Nearby>> { self.nearby.get().and_then(Weak::upgrade) }

    fn chore(&self, c: Chore) {
        if let Some(tx) = lock(&self.chores).as_ref() {
            let _ = tx.send(c);
        }
    }

    /// A link changed or a session attached: connects waiting for one look again.
    fn moved(&self) {
        lock(&self.connects).epoch += 1;
        self.moved.notify_all();
    }

    /// A pair's link changed: noted for a Connect of it under way.
    fn link_moved(&self, address: u64, up: bool) {
        {
            let mut c = lock(&self.connects);
            if c.connecting.contains(&address) {
                if up {
                    c.came_up.insert(address, Instant::now());
                } else if c.came_up.remove(&address).is_some_and(|t| t.elapsed() < DROP_WINDOW) {
                    log::info!("connect {}: the link closed right after it came up", wair_core::mac::format(address));
                    c.dropped.insert(address);
                }
            }
        }
        self.moved();
    }

    /// `ask`: the user wants to press Connect; otherwise Windows' own link is left alone.
    fn manual_signal(self: &Arc<Self>, address: u64, signal: Signal, ask: bool) {
        let Some(manager) = self.manager() else { return };
        {
            let mut c = lock(&self.connects);
            if !ask {
                c.lids.remove(&address);
                return;
            }
            let requested = c.connecting.contains(&address) || c.dropping.contains(&address);
            if !c.lids.entry(address).or_default().observe(signal, Instant::now(), requested) { return; }
            c.dropping.insert(address);
        }
        manager.hold_for_manual_connect(address);
        let parts = self.clone();
        // The Bluetooth listener must stay free to deliver the link-down event.
        let worker = thread::Builder::new().name("manual-lid".into()).spawn(move || {
            manager.reject_auto_link(address);
            lock(&parts.connects).dropping.remove(&address);
            parts.moved();
        });
        if worker.is_err() {
            lock(&self.connects).dropping.remove(&address);
            self.moved();
        }
    }

    fn case_opened(&self, address: u64) {
        let mut c = lock(&self.connects);
        if c.connecting.contains(&address) && !c.cancelled.contains(&address) && c.opened.insert(address) {
            c.epoch += 1;
            self.moved.notify_all();
        }
    }

    /// A request sent while the buds were asleep may never reach them. Wake the
    /// same worker even after its scheduled retry. Renew the budget only once.
    fn page_link(&self, address: u64, up: impl Fn() -> bool, page: impl Fn(), retry_after: Duration) -> (bool, Instant) {
        let mut deadline = Instant::now() + LINK_WAIT;
        let mut renewed = false;
        let mut retried = false;
        loop {
            if up() { return (true, deadline); }
            if lock(&self.connects).cancelled.contains(&address) || Instant::now() >= deadline {
                return (false, deadline);
            }
            page();
            let until = if retried { deadline } else { (Instant::now() + retry_after).min(deadline) };
            self.wait_for(address, until, || {
                up() || (!renewed && lock(&self.connects).opened.contains(&address))
            });
            if up() { return (true, deadline); }
            if !renewed && lock(&self.connects).opened.contains(&address) {
                renewed = true;
                retried = false;
                deadline = Instant::now() + LINK_WAIT;
                log::info!("connect {}: case opened while waiting, retrying audio", wair_core::mac::format(address));
            } else if retried {
                return (false, deadline);
            } else {
                retried = true;
            }
        }
    }

    /// Waits until `done` holds, the deadline passes or the connect is cancelled; `done` runs
    /// again after every link change and attach. False when it never held.
    fn wait_for(&self, address: u64, deadline: Instant, done: impl Fn() -> bool) -> bool {
        loop {
            let seen = lock(&self.connects).epoch;
            if done() {
                return true;
            }
            let mut c = lock(&self.connects);
            while c.epoch == seen {
                let now = Instant::now();
                if now >= deadline || c.cancelled.contains(&address) {
                    return false;
                }
                c = self.moved.wait_timeout(c, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
    }
}

struct Host {
    parts: Arc<Parts>,
    profile: Arc<Profile>,
}

impl NearbyHost for Host {
    fn devices(&self) -> Vec<KnownDevice> { self.parts.manager().map(|m| m.devices()).unwrap_or_default() }
    fn keys(&self, address: u64) -> Option<ProximityKeys> { self.profile.keys(address) }
    fn cipher(&self, key: &[u8; 16]) -> Option<Box<dyn BlockCipher + Send>> {
        Aes128::new(key).ok().map(|c| Box::new(c) as Box<dyn BlockCipher + Send>)
    }
    fn connect_audio(&self, address: u64) -> std::io::Result<()> { audio::connect(address) }
    fn attach(&self, address: u64) -> bool { self.parts.manager().is_some_and(|m| m.connect(address)) }
    fn attached(&self) -> Option<u64> { self.parts.manager()?.session().map(|s| s.address()) }
}

/// An AirPods proximity advert: address, kind (1 random), RSSI, Apple's data after the company ID.
type OnAdvert = dyn Fn(u64, u8, i16, &[u8]) + Send + Sync;

pub struct Runtime {
    pub manager: Arc<ConnectionManager>,
    pub nearby: Arc<Nearby>,
    /// Nearby pairs as their adverts show them in the clear, for pairs without keys.
    pub glance: Arc<Mutex<Glance>>,
    scanner: Arc<BleScanner>,
    /// What an advert does, from Windows' watcher or from the service.
    on_advert: Arc<OnAdvert>,
    stopped: AtomicBool,
    output: Mutex<Option<DefaultOutputWatcher>>,
    parts: Arc<Parts>,
    chores: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Runtime {
    /// Starts everything. `platform` may wrap Windows (the headless example guards Hands-Free).
    pub fn start(
        profile: Arc<Profile>,
        platform: impl FnOnce(WinPlatform) -> Arc<dyn Platform>,
        timings: Timings,
        listener: impl Fn(AppEvent) + Send + Sync + 'static,
    ) -> Self {
        let listener = Arc::new(listener);
        let parts = Arc::new(Parts::default());

        let p = parts.clone();
        let windows = WinPlatform::start(move |e| match e {
            LinkEvent::Changed(a, up) => {
                if let Some(m) = p.manager() {
                    m.link_changed(a, up);
                }
                // No radio-state event exists; a link coming up also means the radio is on.
                if up {
                    p.chore(Chore::RestartScan);
                }
            }
            LinkEvent::DevicesChanged => {
                if let Some(m) = p.manager() {
                    m.link_devices_changed();
                }
            }
            LinkEvent::RadioArrived => p.chore(Chore::RestartScan),
        });

        let (p, l) = (parts.clone(), listener.clone());
        let settings = profile.clone();
        let manager = Arc::new(ConnectionManager::start(profile.clone(), platform(windows), timings, move |e| {
            match &e {
                ManagerEvent::LinkChanged(a, up) => {
                    let ask = settings.lock().settings.ui.asks_before_connect();
                    p.manual_signal(*a, Signal::Link(*up), ask);
                    if let Some(n) = p.nearby() {
                        n.link_changed(*a, *up);
                    }
                    p.link_moved(*a, *up);
                }
                // The nearby refresh reads the manager's devices: not from its own listener.
                ManagerEvent::DevicesChanged => p.chore(Chore::RefreshNearby),
                ManagerEvent::Attached(a) => {
                    if let Some(n) = p.nearby() {
                        n.attached(*a);
                    }
                    p.moved();
                    // The attach may have brought the pair's keys.
                    p.chore(Chore::RefreshNearby);
                }
                _ => {}
            }
            l(AppEvent::Manager(e));
        }));
        parts.manager.set(Arc::downgrade(&manager)).ok();

        let (p, l) = (parts.clone(), listener.clone());
        let settings = profile.clone();
        let host = Arc::new(Host { parts: parts.clone(), profile });
        let nearby = Arc::new(Nearby::start(host, timings, move |e| {
            match &e {
                NearbyEvent::CaseUpdated(adv) => {
                    let ask = settings.lock().settings.ui.asks_before_connect();
                    p.manual_signal(adv.address, Signal::Lid(adv.lid_open && adv.bud_in_case), ask);
                }
                NearbyEvent::CaseOpened(a) => {
                    p.case_opened(*a);
                    let ask = settings.lock().settings.ui.asks_before_connect();
                    if !ask && let Some(m) = p.manager() { m.on_case_opened(*a); }
                }
                _ => {}
            }
            l(AppEvent::Nearby(e));
        }));
        parts.nearby.set(Arc::downgrade(&nearby)).ok();

        let (p, g, l) = (parts.clone(), Arc::new(Mutex::new(Glance::default())), listener.clone());
        let glance = g.clone();
        let on_advert: Arc<OnAdvert> = Arc::new(move |address, kind, rssi, data| {
            if let Some(n) = p.nearby() {
                n.advert(address, kind, rssi, data);
            }
            let seen = lock(&g).advert(address, kind, rssi, data, Instant::now());
            if let Some(seen) = seen {
                l(AppEvent::Glimpse(&seen));
            }
        });
        let a = on_advert.clone();
        let scanner = Arc::new(BleScanner::start(move |address, kind, rssi, data| a(address, kind, rssi, data)));

        let (tx, rx) = mpsc::channel();
        *lock(&parts.chores) = Some(tx);
        let (p, s) = (parts.clone(), Arc::downgrade(&scanner));
        let chores = thread::Builder::new()
            .name("runtime-chores".into())
            .spawn(move || {
                for c in rx {
                    match c {
                        Chore::RestartScan => {
                            if let Some(s) = s.upgrade() {
                                s.restart();
                            }
                        }
                        Chore::RefreshNearby => {
                            if let Some(n) = p.nearby() {
                                n.devices_changed();
                            }
                        }
                    }
                }
            })
            .expect("runtime thread");

        let p = parts.clone();
        let output = DefaultOutputWatcher::start(move || {
            if let Some(m) = p.manager() {
                follow_default_output(&m);
            }
        });

        Self {
            manager,
            nearby,
            glance,
            scanner,
            on_advert,
            stopped: AtomicBool::new(false),
            output: Mutex::new(Some(output)),
            parts,
            chores: Mutex::new(Some(chores)),
        }
    }

    /// An advert the service heard: handled as one from Windows' own watcher, which may hear none.
    pub fn advert(&self, address: u64, kind: u8, rssi: i16, data: &[u8]) {
        if !self.stopped.load(Ordering::SeqCst) {
            (self.on_advert)(address, kind, rssi, data);
        }
    }

    pub fn rejecting_auto_link(&self, address: u64) -> bool {
        lock(&self.parts.connects).dropping.contains(&address)
    }

    /// The pair is being connected by the user.
    pub fn is_connecting(&self, address: u64) -> bool { lock(&self.parts.connects).connecting.contains(&address) }

    /// The user's Connect: the only path besides the nearby offer that pages the AirPods. Through
    /// the pair's nearby offer when there is one; otherwise asks Windows for the audio link (again
    /// after 6 s), then attaches. A case opening can renew the 10 s budget once. An attach the manager makes on its own counts.
    /// Without `attach` (an adapter AAP cannot use) the link alone is the goal. Blocks.
    pub fn connect(&self, address: u64, attach: bool) -> Connected {
        let p = &self.parts;
        let mac = wair_core::mac::format(address);
        {
            let mut c = lock(&p.connects);
            if !c.connecting.insert(address) {
                log::info!("connect {mac}: already connecting");
                return Connected::Quiet;
            }
            if let Some(lid) = c.lids.get_mut(&address) { lid.unsolicited = None; }
            c.cancelled.remove(&address);
            c.came_up.remove(&address);
            c.dropped.remove(&address);
        }
        let attached = || self.manager.session().is_some_and(|s| s.address() == address);
        let link_up = || self.manager.devices().iter().any(|d| d.address == address && d.link_up);

        // Right after a Disconnect, Windows may still be dropping the link; joining it would end disconnected.
        if self.rejecting_auto_link(address) || self.manager.disconnecting() == Some(address) {
            log::info!("connect {mac}: waiting for the disconnect still under way");
            let deadline = Instant::now() + DISCONNECT_WAIT;
            while (self.rejecting_auto_link(address) || self.manager.disconnecting() == Some(address)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
        }

        let offered = attach && self.nearby.offers().iter().any(|o| o.address == address && matches!(o.state, OfferState::Offer | OfferState::Failed));
        let result = if offered {
            log::info!("connect {mac}: through the nearby offer");
            self.nearby.connect(address);
            if attached() { Connected::Yes } else { Connected::Failed }
        } else if !link_up() && bluetooth::interfaces(&bluetooth::RADIO_INTERFACE).is_empty() {
            Connected::BluetoothOff
        } else {
            let (mut ok, deadline) = p.page_link(address, link_up, || {
                log::info!("connect {mac}: link down, asking Windows to connect audio");
                if let Err(e) = audio::connect(address) {
                    log::info!("connect {mac}: audio connect refused: {e}");
                }
            }, PAGE_RETRY_AFTER);
            if !attach {
                // The link alone: no session to wait for. The manager's hold from a Disconnect goes.
                self.manager.release(address);
                if ok || link_up() { Connected::Yes } else { Connected::Failed }
            } else {
                // The manager may still be attaching the pair on its own after the link came up.
                ok = ok && (attached() || self.manager.connect(address) || p.wait_for(address, deadline, attached));
                if ok || attached() { Connected::Yes } else { Connected::Failed }
            }
        };

        let (cancelled, dropped) = {
            let mut c = lock(&p.connects);
            c.connecting.remove(&address);
            c.opened.remove(&address);
            c.came_up.remove(&address);
            (c.cancelled.remove(&address), c.dropped.remove(&address))
        };
        let result = if result == Connected::Failed && dropped && !link_up() { Connected::Dropped } else { result };
        log::info!("connect {mac}: {result:?}, cancelled {cancelled}");
        if cancelled && result != Connected::Yes { Connected::Quiet } else { result }
    }

    /// Stops waiting for the user's Connect of the pair.
    pub fn cancel_connect(&self, address: u64) {
        {
            let mut c = lock(&self.parts.connects);
            if !c.connecting.contains(&address) {
                return;
            }
            log::info!("connect {}: cancel requested", wair_core::mac::format(address));
            c.cancelled.insert(address);
        }
        self.parts.moved.notify_all();
        self.nearby.cancel_connect();
    }

    /// Stops the scan, the nearby logic and the manager, in that order.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        lock(&self.output).take();
        self.scanner.stop();
        lock(&self.parts.chores).take();
        if let Some(h) = lock(&self.chores).take() {
            h.join().ok();
        }
        self.nearby.stop();
        self.manager.stop();
    }
}

/// With several pairs linked, the session goes to the one that is the default output. A default
/// output that is not a linked pair keeps the current session. Never pages.
fn follow_default_output(manager: &ConnectionManager) {
    let attached = manager.session().map(|s| s.address());
    let shown = |a: Option<u64>| a.map_or_else(|| "none".to_string(), wair_core::mac::format);
    for d in manager.devices().into_iter().filter(|d| d.link_up) {
        match audio::is_default_output(d.address) {
            Ok(true) if Some(d.address) == attached => {
                log::info!("follow: default output is the attached pair {}, nothing to do", shown(attached));
                return;
            }
            Ok(true) => {
                log::info!("follow: default output is {}, session {}: following", shown(Some(d.address)), shown(attached));
                manager.follow_default_output(d.address);
                return;
            }
            Ok(false) => {}
            Err(e) => log::warn!("follow: {}: default output check failed: {e}", shown(Some(d.address))),
        }
    }
    log::info!("follow: default output is not a linked pair, keeping session {}", shown(attached));
}

impl Drop for Runtime {
    fn drop(&mut self) { self.stop() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn manual_lid_rejects_unsolicited_links_in_both_orders() {
        let now = Instant::now();
        for (first, second) in [(Signal::Link(true), Signal::Lid(true)), (Signal::Lid(true), Signal::Link(true))] {
            let mut guard = ManualLid::default();
            assert!(!guard.observe(first, now, false));
            assert!(guard.observe(second, now + Duration::from_millis(300), false));
            assert!(!guard.observe(Signal::Lid(true), now + Duration::from_secs(1), false));
        }
    }

    #[test]
    fn repeated_openings_without_close_adverts_are_rearmed() {
        let mut guard = ManualLid::default();
        let start = Instant::now();
        for i in 0..1000 {
            let now = start + Duration::from_secs(i * 60);
            assert!(!guard.observe(Signal::Lid(true), now, false));
            assert!(guard.observe(Signal::Link(true), now, false));
            assert!(!guard.observe(Signal::Link(false), now, false));
        }
    }

    #[test]
    fn repeated_adverts_do_not_reset_an_existing_connection() {
        let mut guard = ManualLid::default();
        let now = Instant::now();
        for i in 0..120 {
            assert!(!guard.observe(Signal::Lid(true), now + Duration::from_secs(i), false));
        }
        assert!(!guard.observe(Signal::Link(true), now + Duration::from_secs(120), false));
    }

    #[test]
    fn same_lid_cannot_drop_a_reconnected_link_twice() {
        let now = Instant::now();
        let mut guard = ManualLid::default();
        assert!(!guard.observe(Signal::Lid(true), now, false));
        assert!(guard.observe(Signal::Link(true), now, false));
        for signal in [Signal::Link(false), Signal::Link(true), Signal::Lid(true)] {
            assert!(!guard.observe(signal, now + Duration::from_secs(1), false));
        }
    }

    #[test]
    fn duplicate_link_up_after_manual_connect_is_not_an_auto_link() {
        let now = Instant::now();
        let mut guard = ManualLid::default();
        assert!(!guard.observe(Signal::Lid(true), now, false));
        assert!(!guard.observe(Signal::Link(true), now, true));
        assert!(!guard.observe(Signal::Link(true), now + Duration::from_secs(1), false));
    }

    #[test]
    fn manual_lid_spares_explicit_and_established_connections() {
        let now = Instant::now();
        let mut guard = ManualLid::default();
        assert!(!guard.observe(Signal::Link(true), now, true));
        assert!(!guard.observe(Signal::Lid(true), now, false));
        assert!(!guard.observe(Signal::Link(true), now, true));
        assert!(!guard.observe(Signal::Lid(false), now, false));
        assert!(!guard.observe(Signal::Link(true), now, false));
        assert!(!guard.observe(Signal::Lid(true), now + Duration::from_secs(10), false));
        assert!(!guard.observe(Signal::Link(false), now + Duration::from_secs(11), false));
    }

    #[test]
    fn lid_wakes_pending_request_before_or_after_scheduled_retry() {
        for open_on in [1, 2] {
            let p = Parts::default();
            lock(&p.connects).connecting.insert(1);
            let calls = Cell::new(0);
            let retry = if open_on == 1 { PAGE_RETRY_AFTER } else { Duration::ZERO };
            let (ok, deadline) = p.page_link(1, || calls.get() > open_on, || {
                calls.set(calls.get() + 1);
                if calls.get() == open_on { p.case_opened(1); }
            }, retry);
            assert!(ok);
            assert_eq!(calls.get(), open_on + 1);
            assert!(deadline.saturating_duration_since(Instant::now()) > Duration::from_secs(9));
        }
    }

    #[test]
    fn lid_cannot_start_a_request_or_revive_a_cancelled_one() {
        let p = Parts::default();
        p.case_opened(1);
        assert!(lock(&p.connects).opened.is_empty());
        lock(&p.connects).connecting.insert(1);
        let calls = Cell::new(0);
        let (ok, _) = p.page_link(1, || false, || {
            calls.set(calls.get() + 1);
            p.case_opened(2);
            assert!(lock(&p.connects).opened.is_empty());
            lock(&p.connects).cancelled.insert(1);
            p.case_opened(1);
        }, Duration::ZERO);
        assert!(!ok);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn lid_interrupts_sleep_and_bud_removal_does_not_renew_again() {
        let p = Parts::default();
        lock(&p.connects).connecting.insert(1);
        let calls = Cell::new(0);
        let second = Cell::new(None);
        let (sent, received) = mpsc::channel();
        let start = Instant::now();
        let (ok, deadline) = thread::scope(|scope| {
            let parts = &p;
            scope.spawn(move || {
                received.recv_timeout(Duration::from_secs(2)).unwrap();
                thread::sleep(Duration::from_millis(30));
                parts.case_opened(1);
            });
            p.page_link(1, || calls.get() == 3, || {
                calls.set(calls.get() + 1);
                match calls.get() {
                    1 => sent.send(()).unwrap(),
                    2 => {
                        second.set(Some(Instant::now()));
                        p.case_opened(1);
                    }
                    _ => {}
                }
            }, Duration::from_millis(500))
        });
        assert!(ok);
        let second = second.get().unwrap();
        assert!(second.duration_since(start) < Duration::from_millis(500));
        assert!(deadline > start + LINK_WAIT);
        assert!(deadline <= second + LINK_WAIT);
    }
}
