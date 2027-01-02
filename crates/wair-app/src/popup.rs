//! The nearby popup: a card at the bottom-right corner that never takes focus.
//!
//! Views, as in the current app: the case-open battery card, the offer to connect a nearby pair,
//! connecting, connected, failed, and a list when several pairs are nearby. It shows the core's
//! offers and case card ([`live`]); the tray's demo items start each flow with simulated data.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rune::{
    Align, Cx, DisplayTarget, OverlayPlacement, El, Image, ImageCache, ImageLimits, OverlayHandle, Shadow, SurfaceFit, SystemMaterial,
    Tx, Waker, col, el, icon, row, text, TextStyle,
};

use crate::backend::{self, Snapshot};
use crate::i18n::{t, tf};
use crate::ui::{self, Pal, label};
use wair_core::device::{Battery, BatteryStatus};
use wair_core::nearby::OfferState;
use wair_win::pointer::{self, Button};

pub const WINDOW: (f32, f32) = (384.0, 620.0);
const CARD_W: f32 = 352.0;
/// The art's width; the batteries' halves line up with it.
const ART_W: f32 = 300.0;
/// A finished connection or an open case stays on screen this long, or until the pointer leaves it.
const SHOWN_FOR: Duration = Duration::from_secs(12);
/// What is left at least once the pointer leaves the card.
const LEAVE_FOR: Duration = Duration::from_secs(3);
const CONNECT_TAKES: Duration = Duration::from_millis(2200);
const BATTERY_TICK: Duration = Duration::from_millis(2500);
const DOUBLE_CLICK: Duration = Duration::from_millis(600);
/// How long a live offer shows as the case card first: Windows took 1.2 to 2.2 s to reconnect the
/// pair it last had in the live tests. Not when the user asked to press Connect.
const REVEAL_AFTER: Duration = Duration::from_secs(3);
/// The overlay's handle, so the popup can hide itself and the tray can drive it.
pub static HANDLE: OnceLock<OverlayHandle<PopupState>> = OnceLock::new();
/// Opens the main window (set by `main`).
pub static OPEN_MAIN: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// The animations, by the model table's art name.
pub const ARTS: [(&str, &[u8]); 3] = [
    ("pro", include_bytes!("../assets/airpods-pro-3.webp")),
    ("airpods4", include_bytes!("../assets/airpods-4-anc.webp")),
    ("max", include_bytes!("../assets/airpods-max.webp")),
];

/// The animation for a model's art name ("airpods" has none of its own yet).
pub fn art_of(art: &str) -> &'static str {
    match art {
        "max" => "max",
        "airpods4" | "airpods" => "airpods4",
        _ => "pro",
    }
}

#[derive(Clone, Copy)]
pub struct Bat {
    pub pct: u8,
    pub charging: bool,
}

const fn bat(pct: u8, charging: bool) -> Option<Bat> { Some(Bat { pct, charging }) }

#[derive(Clone)]
pub struct Device {
    /// 0 for the demos' simulated pairs.
    pub address: u64,
    pub name: String,
    pub art: &'static str,
    pub left: Option<Bat>,
    pub right: Option<Bat>,
    pub case: Option<Bat>,
    /// Over-ear headphones report one battery.
    pub headphone: Option<Bat>,
    /// The connect needs a bud out of the case ([`NearbyOffer::take_out`](wair_core::nearby::NearbyOffer)).
    pub take_out: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum View {
    /// The case of an attached pair was opened.
    CaseOpen,
    /// Manual mode: Windows already has the pair, show only the batteries.
    Batteries,
    /// A pair connected to another device is nearby: offer to connect it here.
    Offer,
    Connecting,
    Connected,
    Failed,
    /// Several pairs are nearby: pick one.
    Several,
}

/// What the tray's demo items start.
#[derive(Clone, Copy)]
pub enum Demo {
    CaseOpen,
    Nearby,
    NearbyMax,
    Several,
    Fails,
}

/// Keep the tray icon inside the transparent overlay so the first and last
/// frames can reach it. The resting card stays clear of the taskbar.
#[derive(Clone, Copy)]
struct Anchor {
    pivot: (f32, f32),
    gap: f32,
    above: bool,
}

impl Default for Anchor {
    fn default() -> Self { Self { pivot: (0.5, 1.0), gap: 16.0, above: true } }
}

fn place_at_icon(icon: (f32, f32), half_height: f32, work: [f32; 4]) -> ((f32, f32), Anchor) {
    let [left, top, right, bottom] = work;
    let (w, h) = WINDOW;
    let x = (icon.0 - w * 0.5).clamp(left, (right - w).max(left));
    let above = icon.1 >= (top + bottom) * 0.5;
    let (y, gap) = if above {
        let end = icon.1 + 12.0;
        (end - h, end - (icon.1 - half_height).min(bottom) + 8.0)
    } else {
        let start = icon.1 - 12.0;
        (start, (icon.1 + half_height).max(top) - start + 8.0)
    };
    let pivot = ((icon.0 - x) / w, (icon.1 - y) / h);
    ((x, y), Anchor { pivot, gap, above })
}

fn tray_anchor(h: &OverlayHandle<PopupState>, click: Option<(i32, i32)>) -> Anchor {
    let rect = crate::TRAY.get().and_then(|m| m.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.rect());
    let center = rect.map(|[x, y, w, h]| (x + w / 2, y + h / 2));
    // An overflow icon can disappear before Explorer answers the bounds query.
    let at = click.filter(|&pt| !rect.is_some_and(|r| tray_contains(r, pt))).or(center);
    if let Some((px, py)) = at && let Some(d) = rune::displays().into_iter().find(|d| {
        ((px - d.position.0) as u32) < d.size.0 && ((py - d.position.1) as u32) < d.size.1
    }) {
        let k = d.scale as f32;
        let ((wx, wy), (ww, wh)) = d.work_area();
        let local = |x: i32, y: i32| ((x - d.position.0) as f32 / k, (y - d.position.1) as f32 / k);
        let (left, top) = local(wx, wy);
        let work = [left, top, left + ww as f32 / k, top + wh as f32 / k];
        let half = rect.filter(|_| at == center).map_or(10.0, |r| r[3] as f32 / (2.0 * k));
        let ((x, y), anchor) = place_at_icon(local(px, py), half, work);
        h.set_display(d.id.map_or(DisplayTarget::Primary, DisplayTarget::Id));
        h.set_placement(Some(OverlayPlacement::Rect { x, y, width: WINDOW.0, height: WINDOW.1 }));
        return anchor;
    }
    h.set_display(DisplayTarget::Primary);
    h.set_placement(Some(OverlayPlacement::Edge { edge: rune::ScreenEdge::Bottom, margin: 0.0, align: Align::End, inset: 0.0 }));
    Anchor::default()
}

// Scale a single composited card, keeping the layout and text metrics stable.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pose {
    x: f32,
    y: f32,
    alpha: f32,
}

impl Pose {
    const CLOSED: Self = Self { x: 0.065, y: 0.055, alpha: 0.0 };
    const OPEN: Self = Self { x: 1.0, y: 1.0, alpha: 1.0 };

    fn sample(self, opening: bool, t: f32) -> Self {
        let smooth = |v: f32| { let v = v.clamp(0.0, 1.0); v * v * (3.0 - 2.0 * v) };
        if opening {
            // Damped step response. The vertical spring leads and overshoots more.
            let spring = |from: f32, damping: f32, frequency: f32| {
                let a = frequency * t;
                1.0 - (1.0 - from) * (-damping * t).exp() * (a.cos() + damping / frequency * a.sin())
            };
            Self {
                x: spring(self.x, 7.8, 6.0),
                y: spring(self.y, 7.7, 6.4),
                alpha: self.alpha + (1.0 - self.alpha) * smooth(t * 4.0),
            }
        } else {
            let end = Self::CLOSED;
            Self {
                x: self.x + (end.x - self.x) * smooth(t * (0.7 + 0.3 * t)),
                y: self.y + (end.y - self.y) * smooth(t * (0.65 + 0.35 * t)),
                alpha: self.alpha * (1.0 - smooth((t - 0.42) / 0.58)),
            }
        }
    }
}

struct CardMotion {
    anchor: Anchor,
    pose: Pose,
    from: Pose,
    start: Option<f64>,
    // Only a fresh show waits for the compositor. Reversals keep their current pose.
    awaiting_frame: Option<Instant>,
    opening: bool,
    moving: bool,
    tray_exit: bool,
}

impl Default for CardMotion {
    fn default() -> Self {
        Self { anchor: Anchor::default(), pose: Pose::CLOSED, from: Pose::CLOSED, start: None, awaiting_frame: None, opening: false, moving: false, tray_exit: false }
    }
}

impl CardMotion {
    fn target(&mut self, open: bool, tx: &mut Tx) {
        self.move_to(open, None, tx);
    }

    fn move_to(&mut self, open: bool, click: Option<(i32, i32)>, tx: &mut Tx) {
        if self.opening == open { return; }
        if open && !self.moving && let Some(h) = HANDLE.get() {
            self.anchor = tray_anchor(h, click);
        }
        self.from = self.pose;
        self.opening = open;
        self.moving = true;
        self.start = None;
        self.awaiting_frame = None;
        if open {
            self.tray_exit = false;
            if let Some(h) = HANDLE.get() {
                h.show();
                if self.from == Pose::CLOSED {
                    let ticket = Instant::now();
                    self.awaiting_frame = Some(ticket);
                    h.after_presented(move |s, _, tx| s.motion.frame_ready(ticket, tx));
                }
            }
        }
        tx.wake_after(Duration::ZERO);
    }

    fn frame_ready(&mut self, ticket: Instant, tx: &mut Tx) {
        // A late callback from a previous opening must not start a later one.
        if self.awaiting_frame == Some(ticket) {
            self.awaiting_frame = None;
            tx.wake_after(Duration::ZERO);
        }
    }

    fn step(&mut self, clock: f64, tx: &mut Tx) {
        if let Some(ticket) = self.awaiting_frame {
            // Don't spin or leave an invisible card if presentation feedback is lost.
            let remaining = Duration::from_secs(2).saturating_sub(ticket.elapsed());
            if !remaining.is_zero() {
                tx.wake_after(remaining);
                return;
            }
            self.awaiting_frame = None;
        }
        let elapsed = (clock - *self.start.get_or_insert(clock)).max(0.0);
        let t = (elapsed / if self.opening { 0.36 } else { 0.19 }) as f32;
        if t >= 1.0 {
            self.moving = false;
            self.pose = if self.opening { Pose::OPEN } else { Pose::CLOSED };
            if !self.opening && let Some(h) = HANDLE.get() { h.hide(); }
        } else {
            self.pose = self.from.sample(self.opening, t);
            tx.wake_after(Duration::ZERO);
        }
        tx.instant();
    }
}

pub struct PopupState {
    motion: CardMotion,
    quick: bool,
    target: Option<backend::Pair>,
    /// The pointer is over the card, which then doesn't close on its own.
    hovering: bool,
    /// The last press of a button that another one replaces in the same place.
    pressed: Option<Instant>,
    /// Windows' own link is dropped: the offer is not about another device.
    ask: bool,
    pending: Option<Instant>,
    spinner_time: f64,
    attached: Option<Device>,
    controls: Option<backend::Live>,
    volume: Option<i32>,
    refresh: Option<Instant>,
    outside: OutsideClick,
    dragging: bool,
    pub view: View,
    pub devices: Vec<Device>,
    pub active: usize,
    /// Shows the "simulated batteries" note.
    pub preview: bool,
    /// Shows the core's offers and case card, not a demo.
    pub live: bool,
    /// What the live content was made from, to tell a new presentation from an update.
    shown: Vec<u64>,
    case_presentation: u64,
    fail_next: bool,
    /// Bumped on every new presentation, so the card plays its entrance again.
    epoch: u32,
    // The first advert can precede the automatic connection worker's first report.
    auto_pending_until: Option<Instant>,
    /// The offer a case card stands in for, since when, and when its buttons are due.
    held: Option<View>,
    offer_since: Option<(Vec<u64>, Instant)>,
    reveal_at: Option<Instant>,
    connect_at: Option<Instant>,
    close_at: Option<Instant>,
    tick_at: Option<Instant>,
    _cache: Option<ImageCache>,
    animations: Vec<(&'static str, Image)>,
}

impl Default for PopupState {
    fn default() -> Self {
        let mut s = PopupState {
            motion: CardMotion::default(),
            quick: false,
            target: None,
            hovering: false,
            pressed: None,
            ask: false,
            pending: None,
            spinner_time: 0.0,
            attached: None,
            controls: None,
            volume: None,
            refresh: None,
            outside: OutsideClick::default(),
            dragging: false,
            view: View::CaseOpen,
            devices: Vec::new(),
            active: 0,
            preview: true,
            live: false,
            shown: Vec::new(),
            case_presentation: 0,
            fail_next: false,
            epoch: 0,
            auto_pending_until: None,
            held: None,
            offer_since: None,
            reveal_at: None,
            connect_at: None,
            close_at: None,
            tick_at: None,
            _cache: None,
            animations: Vec::new(),
        };
        apply(&mut s, Demo::CaseOpen);
        s
    }
}

pub fn setup(s: &mut PopupState, waker: Waker) {
    // Stream the animations instead of keeping every decoded frame (90 MB each eager, under 2 MB streamed).
    let cache = ImageCache::new(waker)
        .with_default_limits(ImageLimits::new().with_stream_animations_over(4 << 20).with_mips(false));
    s.animations = ARTS.iter().map(|(art, bytes)| (*art, cache.load(*bytes))).collect();
    s._cache = Some(cache);
}

// ---- mock devices -----------------------------------------------------------------------------

fn demo(name: &str, art: &'static str, [left, right, case, headphone]: [Option<Bat>; 4]) -> Device {
    Device { address: 0, name: name.into(), art, left, right, case, headphone, take_out: false }
}
fn pro3_in_case() -> Device { demo("AirPods Pro 3", "pro", [bat(85, true), bat(90, true), bat(65, false), None]) }
fn pro3() -> Device { demo("AirPods Pro 3", "pro", [bat(85, false), bat(90, false), bat(65, false), None]) }
fn four() -> Device { demo("AirPods 4", "airpods4", [bat(42, false), bat(38, false), bat(8, false), None]) }
fn max() -> Device { demo("AirPods Max", "max", [None, None, None, bat(58, false)]) }

/// Puts the popup in a demo's first state, without timers (also used by the headless scenes).
fn apply(s: &mut PopupState, demo: Demo) {
    s.epoch += 1;
    s.active = 0;
    s.auto_pending_until = None;
    unhold(s);
    s.quick = false;
    s.dragging = false;
    s.hovering = false;
    s.preview = true;
    s.live = false;
    s.shown.clear();
    s.fail_next = false;
    s.connect_at = None;
    s.close_at = None;
    s.tick_at = None;
    (s.devices, s.view) = match demo {
        Demo::CaseOpen => (vec![pro3_in_case()], View::CaseOpen),
        Demo::Nearby => (vec![pro3()], View::Offer),
        Demo::NearbyMax => (vec![max()], View::Offer),
        Demo::Several => (vec![pro3(), four(), max()], View::Several),
        Demo::Fails => (vec![four()], View::Offer),
    };
    s.fail_next = matches!(demo, Demo::Fails);
}

/// Starts a demo: resets the state, then shows the popup.
pub fn start(s: &mut PopupState, demo: Demo, tx: &mut Tx) {
    apply(s, demo);
    s.motion.target(true, tx);
    let now = Instant::now();
    if s.view == View::CaseOpen {
        s.close_at = Some(now + SHOWN_FOR);
        s.tick_at = Some(now + BATTERY_TICK);
    }
    tx.animated();
    schedule(s, tx);
}

// ---- actions ----------------------------------------------------------------------------------

// Windows activates the tray on left-button UP. Dismissing on the corresponding
// DOWN would make that activation open the panel again.
#[derive(Default)]
struct OutsideClick {
    down: bool,
    waiting_for_release: bool,
    fallback: Option<Instant>,
}

fn tray_contains([left, top, width, height]: [i32; 4], (x, y): (i32, i32)) -> bool {
    (left..left.saturating_add(width)).contains(&x) && (top..top.saturating_add(height)).contains(&y)
}

impl OutsideClick {
    fn should_close(&mut self, now: Instant, button: Option<Button>, outside: impl FnOnce() -> bool,
                    over_tray: impl FnOnce() -> Option<bool>) -> bool {
        let pressed = button.is_some() && !self.down;
        self.down = button.is_some();
        if pressed && outside() {
            if button == Some(Button::Other) { return true; }
            match over_tray() {
                Some(inside) => return !inside,
                // Explorer may not expose a rect for icons in the overflow flyout.
                // Give the tray callback first refusal, even after a long press.
                None => self.waiting_for_release = true,
            }
        }
        if !self.down && self.waiting_for_release {
            self.waiting_for_release = false;
            self.fallback = Some(now + Duration::from_millis(80));
        }
        self.fallback.is_some_and(|due| now >= due)
    }
}

/// The tray panel shares the overlay, but stays open until dismissed.
pub fn toggle() {
    let Some(h) = HANDLE.get() else { return };
    let click = pointer::position();
    h.update(move |s, tx| {
        if s.quick {
            dismiss(s, tx);
            return;
        }
        s.auto_pending_until = None;
        unhold(s);
        s.quick = true;
        s.hovering = false;
        s.live = true;
        s.preview = false;
        s.active = 0;
        s.view = View::Connected;
        s.devices = s.attached.clone().into_iter().collect();
        s.shown.clear();
        s.connect_at = None;
        s.tick_at = None;
        s.close_at = None;
        s.dragging = false;
        s.outside = OutsideClick { down: pointer::pressed_button().is_some(), ..Default::default() };
        s.volume = s.attached.as_ref().and_then(|_| wair_win::audio::master_volume(None).ok());
        s.refresh = Some(Instant::now() + Duration::from_millis(250));
        s.epoch += 1;
        s.motion.move_to(true, click, tx);
        tx.animated();
        schedule(s, tx);
    });
}

fn retry_busy(s: &PopupState) -> bool {
    s.pending.is_some() || s.target.as_ref().is_some_and(|p| p.conn == backend::Conn::Connecting)
}

fn spinning(s: &PopupState) -> bool {
    if s.quick {
        s.devices.is_empty() && retry_busy(s)
    } else {
        s.view == View::Connecting && (!s.live || !s.shown.is_empty())
    }
}

fn schedule(s: &PopupState, tx: &mut Tx) {
    if spinning(s) {
        tx.wake_after(Duration::ZERO);
    }
    if s.quick {
        tx.wake_after(Duration::from_millis(16));
    } else if s.live && matches!(s.view, View::Connected | View::CaseOpen) && s.close_at.is_some() {
        tx.wake_after(Duration::from_millis(250));
    }
    // A dragged card looks again soon; one under the pointer is woken by the pointer leaving.
    let close = if s.dragging { Some(Instant::now() + Duration::from_millis(50)) } else { s.close_at.filter(|_| !s.hovering) };
    if let Some(next) = [s.connect_at, close, s.tick_at, s.reveal_at].into_iter().flatten().min() {
        tx.wake_after(next.saturating_duration_since(Instant::now()));
    }
}

fn connect(s: &mut PopupState, index: usize, tx: &mut Tx) {
    s.pressed = Some(Instant::now());
    s.active = index;
    s.view = View::Connecting;
    tx.wake_after(Duration::ZERO);
    if s.live {
        // The core's offer moves to Connecting, then to its result, through the next snapshots.
        if let (Some(core), Some(d)) = (backend::get(), s.devices.get(index)) {
            core.connect(d.address);
        }
        return;
    }
    s.connect_at = Some(Instant::now() + CONNECT_TAKES);
    schedule(s, tx);
}

fn cancel(s: &mut PopupState) {
    if s.quick {
        if s.attached.is_some() || !retry_busy(s) { return; }
        s.pending = None;
        if s.live && let Some(pair) = &s.target {
            crate::command(|core| core.cancel_connect(pair.address));
        }
        return;
    }
    if s.view != View::Connecting { return; }
    s.auto_pending_until = None;
    s.connect_at = None;
    s.view = View::Offer;
    if let (true, Some(core)) = (s.live, backend::get()) {
        if let Some(d) = s.devices.get(s.active) {
            core.cancel_connect(d.address);
            core.cancel_offer(d.address);
        }
    }
}

/// Whether a press is the second half of a double click: Connect, Cancel and Disconnect take each
/// other's place, and the second click must not undo the first.
fn again(s: &mut PopupState) -> bool {
    let now = Instant::now();
    if s.pressed.is_some_and(|at| now.saturating_duration_since(at) < DOUBLE_CLICK) { return true; }
    s.pressed = Some(now);
    false
}

fn dismiss(s: &mut PopupState, tx: &mut Tx) {
    s.motion.tray_exit = s.quick;
    s.auto_pending_until = None;
    unhold(s);
    s.hovering = false;
    s.quick = false;
    if s.view == View::Connecting { s.view = View::Offer; }
    s.dragging = false;
    s.connect_at = None;
    s.close_at = None;
    s.tick_at = None;
    if s.live && !s.shown.is_empty() {
        // Hidden until the next lid opening; an empty snapshot follows.
        let shown = s.shown.clone();
        if let Some(core) = backend::get() {
            core.dismiss(&shown);
        }
        s.shown.clear();
    }
    s.motion.target(false, tx);
}

/// Forgets an offer waiting for its buttons.
fn unhold(s: &mut PopupState) {
    s.held = None;
    s.offer_since = None;
    s.reveal_at = None;
}

/// The pointer came over the card or left it.
fn hover(s: &mut PopupState, inside: bool, tx: &mut Tx) {
    s.hovering = inside;
    if !inside && let Some(at) = s.close_at {
        s.close_at = Some(at.max(Instant::now() + LEAVE_FOR));
    }
    schedule(s, tx);
}

pub(crate) fn bat_of(b: Battery) -> Option<Bat> { b.percent.map(|pct| Bat { pct, charging: b.status == BatteryStatus::Charging }) }

pub fn live(snap: &Snapshot) {
    let Some(h) = HANDLE.get() else { return };
    h.update(live_update(snap));
}

fn live_update(snap: &Snapshot) -> impl FnOnce(&mut PopupState, &mut Tx) + Send + 'static {
    let manual = snap.manual_attachment;
    let mut offers = snap.offers.clone();
    let auto = snap.prefs.connect_on_open;
    let ask = snap.prefs.ask_before_connect;
    // Windows promotes a nearby offer as soon as the link comes up, even
    // without a click or a session. That link is dropped when the user wants to
    // press Connect: only an actual attachment can show success.
    if ask {
        offers.retain_mut(|offer| {
            if offer.state == OfferState::Connected {
                if snap.attached == Some(offer.address) { return false; }
                offer.state = OfferState::Offer;
            }
            true
        });
    }
    // The existing backend owns the actual connect attempt. Do not start a second one.
    for offer in &mut offers {
        if auto && offer.state == OfferState::Offer && snap.pair(offer.address).is_some_and(|p| p.conn == backend::Conn::Connecting) {
            offer.state = OfferState::Connecting;
        }
    }
    let case = snap.case.clone();
    let pairs = snap.pairs.clone();
    let attached = snap.attached.and_then(|id| snap.pair(id)).map(|pair| {
        let live = snap.live.clone().unwrap_or_default();
        Device {
            address: pair.address, name: pair.name.clone(), art: art_of(pair.model.art),
            left: bat_of(live.left), right: bat_of(live.right),
            case: bat_of(live.case), headphone: bat_of(live.headphone), take_out: false,
        }
    });
    let controls = snap.live.clone().filter(|_| !snap.limited());
    move |s, tx| {
        s.ask = ask;
        let old = s.attached.as_ref().map(|d| d.address);
        let current = attached.as_ref().map(|d| d.address);
        // Prefer the last attached pair, falling back to the same first pair as Home.
        let preferred = current.or(old).or_else(|| s.target.as_ref().map(|p| p.address));
        let target = pairs.iter().find(|p| Some(p.address) == preferred).or_else(|| pairs.first());
        if target.map(|p| p.address) != s.target.as_ref().map(|p| p.address) || current.is_some() {
            s.pending = None;
        }
        s.target = target.cloned();
        s.attached = attached;
        s.controls = controls;
        if current != old {
            s.dragging = false;
            s.volume = current.and_then(|_| wair_win::audio::master_volume(None).ok());
            s.refresh = Some(Instant::now() + Duration::from_millis(250));
        }
        if s.quick {
            s.devices = s.attached.clone().into_iter().collect();
            schedule(s, tx);
            return;
        }
        // A demo on screen keeps it until it closes.
        if !s.live && s.close_at.or(s.connect_at).is_some() {
            return;
        }
        // Keep the same card when the offer disappears as the session attaches.
        // Windows' own link counts while its offer is on screen; otherwise nobody asked for a card.
        let offered = !ask && s.live && current.is_some_and(|a| s.shown.contains(&a));
        let success = current != old && (auto || manual || offered);
        let continuing = current == old && s.live && s.view == View::Connected && s.close_at.is_some();
        if current.is_some() && (success || continuing) {
            if current != old {
                s.auto_pending_until = None;
                unhold(s);
                s.close_at = Some(Instant::now() + SHOWN_FOR);
                s.connect_at = None;
                s.tick_at = None;
                s.live = true;
                s.preview = false;
                s.view = View::Connected;
                s.active = 0;
                s.shown = current.into_iter().collect();
                s.motion.target(true, tx);
                tx.animated();
            }
            s.devices = s.attached.clone().into_iter().collect();
            schedule(s, tx);
            return;
        }
        let (devices, view, presentation): (Vec<Device>, View, u64) = if !offers.is_empty() {
            let devices = offers
                .iter()
                .map(|o| Device {
                    address: o.address,
                    name: o.name.clone(),
                    art: art_of(o.model.art),
                    left: bat_of(o.batteries.left),
                    right: bat_of(o.batteries.right),
                    case: bat_of(o.batteries.case),
                    headphone: bat_of(o.batteries.headphone),
                    take_out: o.take_out,
                })
                .collect();
            let view = match offers.as_slice() {
                [one] => match one.state {
                    OfferState::Offer => View::Offer,
                    OfferState::Connecting => View::Connecting,
                    OfferState::Connected => View::Connected,
                    OfferState::Failed => View::Failed,
                },
                _ if offers.iter().any(|o| o.state != OfferState::Offer) => {
                    // One of several is connecting or done: show that one.
                    let i = offers.iter().position(|o| o.state != OfferState::Offer).unwrap_or(0);
                    s.active = i;
                    match offers[i].state {
                        OfferState::Connecting => View::Connecting,
                        OfferState::Connected => View::Connected,
                        _ => View::Failed,
                    }
                }
                _ => View::Several,
            };
            (devices, view, 0)
        } else if let Some((adv, presentation)) = &case {
            let b = &adv.batteries;
            let d = Device {
                address: adv.address,
                name: adv.name.clone(),
                art: art_of(adv.model.art),
                left: bat_of(b.left),
                right: bat_of(b.right),
                case: bat_of(b.case),
                headphone: bat_of(b.headphone),
                take_out: false,
            };
            (vec![d], if auto { View::CaseOpen } else { View::Batteries }, *presentation)
        } else {
            hide_live_card(s, tx);
            return;
        };
        let auto_open = auto && matches!(offers.as_slice(), [one] if !one.model.single_battery);
        let view = if auto || ask { unhold(s); view } else { hold(s, &devices, view, !offers.is_empty()) };
        present_card(s, tx, devices, view, presentation, auto_open);
    }
}

/// The case card in place of an offer until its buttons are due; a link that comes up first turns
/// the offer Connected, and the buttons never show.
fn hold(s: &mut PopupState, devices: &[Device], view: View, offered: bool) -> View {
    if !matches!(view, View::Offer | View::Several) {
        // A cancelled or failed connect goes back to its buttons at once.
        s.held = None;
        s.reveal_at = None;
        if !offered { s.offer_since = None; }
        return view;
    }
    let addresses: Vec<u64> = devices.iter().map(|d| d.address).collect();
    let now = Instant::now();
    let since = match &s.offer_since {
        Some((a, at)) if *a == addresses => *at,
        _ => {
            s.offer_since = Some((addresses, now));
            now
        }
    };
    let due = since + REVEAL_AFTER;
    let held = now < due;
    s.held = held.then_some(view);
    s.reveal_at = held.then_some(due);
    if held { View::Batteries } else { view }
}

// Leave the visible card intact until the exit animation has finished.
fn hide_live_card(s: &mut PopupState, tx: &mut Tx) {
    s.auto_pending_until = None;
    unhold(s);
    s.hovering = false;
    if s.live && !s.shown.is_empty() {
        s.shown.clear();
        s.close_at = None;
        s.motion.target(false, tx);
    }
}

// Display offers immediately, including their actions, while Windows reconnects.
fn present_card(s: &mut PopupState, tx: &mut Tx, devices: Vec<Device>, view: View, presentation: u64, auto_open: bool) {
    let addresses: Vec<u64> = devices.iter().map(|d| d.address).collect();
    let now = Instant::now();
    let fresh = !s.live || s.shown.is_empty() || addresses != s.shown || presentation != s.case_presentation;
    if auto_open && view == View::Offer {
        if fresh { s.auto_pending_until = Some(now + Duration::from_secs(1)); }
    } else {
        s.auto_pending_until = None;
    }
    let view = if s.auto_pending_until.is_some() { View::Connecting } else { view };
    if devices.len() < 2 || view == View::Several {
        s.active = 0;
    }
    s.live = true;
    s.preview = false;
    s.devices = devices;
    let was = s.view;
    s.view = view;
    s.shown = addresses;
    s.case_presentation = presentation;
    s.connect_at = None;
    s.tick_at = None;
    // A finished connection and a case card close on their own; a Connected offer is then dismissed.
    if s.held.is_some() {
        // Its buttons come next.
        s.close_at = None;
    } else if (view == View::Connected && was != View::Connected) || (matches!(view, View::CaseOpen | View::Batteries) && (fresh || was != view)) {
        s.close_at = Some(now + SHOWN_FOR);
    } else if !matches!(view, View::Connected | View::CaseOpen | View::Batteries) {
        s.close_at = None;
    }
    if fresh {
        s.epoch += 1;
        s.motion.target(true, tx);
    }
    tx.animated();
    schedule(s, tx);
}

fn open_main(s: &mut PopupState, tx: &mut Tx) {
    if let Some(open) = OPEN_MAIN.get() {
        open();
    }
    dismiss(s, tx);
}

/// Runs the timers: connection result, live battery changes, and closing.
pub fn poll(s: &mut PopupState, clock: f64, tx: &mut Tx) -> bool {
    let now = Instant::now();
    let mut changed = spinning(s);
    if changed { s.spinner_time = clock; }
    if s.motion.moving {
        s.motion.step(clock, tx);
        changed = true;
    }
    if s.auto_pending_until.is_some_and(|until| now >= until) {
        // No attempt was reported (for example, a debounced lid event).
        s.auto_pending_until = None;
        s.view = View::Offer;
        changed = true;
    }
    if s.reveal_at.is_some_and(|t| now >= t) {
        // Nothing connected the pair in time: the offer's buttons show.
        s.reveal_at = None;
        if let Some(view) = s.held.take() {
            s.view = view;
            s.close_at = None;
            tx.animated();
            changed = true;
        }
    }
    if s.pending.is_some_and(|until| now >= until) {
        s.pending = None;
        changed = true;
    }
    if s.quick {
        let button = pointer::pressed_button();
        let pos = if button.is_some() && !s.outside.down && !s.dragging { pointer::position() } else { None };
        if s.outside.should_close(now, button,
            || pos.is_some_and(|at| pointer::outside_window("wair-pods popup", at)),
            || {
                let tray = crate::TRAY.get()?.lock().unwrap_or_else(|e| e.into_inner());
                Some(tray_contains(tray.as_ref()?.rect()?, pos?))
            },
        ) {
            dismiss(s, tx);
            return true;
        }
    }
    if s.live && (s.quick || s.close_at.is_some()) && matches!(s.view, View::Connected | View::CaseOpen)
        && s.attached.is_some() && !s.dragging && s.refresh.is_none_or(|at| now >= at) {
        let value = wair_win::audio::master_volume(None).ok();
        changed |= value != s.volume;
        s.volume = value;
        s.refresh = Some(now + Duration::from_millis(250));
    }
    if s.connect_at.is_some_and(|t| now >= t) {
        s.connect_at = None;
        if s.fail_next {
            s.fail_next = false;
            s.view = View::Failed;
        } else {
            s.view = View::Connected;
            s.close_at = Some(now + SHOWN_FOR);
        }
        tx.animated();
        changed = true;
    }
    if s.tick_at.is_some_and(|t| now >= t) {
        // While the case is open, the buds in it charge a little.
        if let Some(d) = s.devices.get_mut(s.active) {
            for b in [&mut d.left, &mut d.right, &mut d.case].into_iter().flatten() {
                if b.charging && b.pct < 100 {
                    b.pct += 1;
                }
            }
        }
        s.tick_at = Some(now + BATTERY_TICK);
        changed = true;
    }
    if s.close_at.is_some_and(|t| now >= t) && !s.dragging && !s.hovering {
        dismiss(s, tx);
    }
    schedule(s, tx);
    changed
}

// ---- view -------------------------------------------------------------------------------------

pub fn view(s: &PopupState, cx: &mut Cx<PopupState>) -> El {
    let p = ui::pal(ui::begin_frame(cx.system_dark()));
    let body = match s.view {
        View::Several => several(s, &p),
        View::Failed => failed(s, &p),
        _ => device(s, &p),
    };
    // A zero-opacity subtree is culled. Prime text, images and shadows on the
    // tiny first frame instead of stalling the first visible spring frames.
    let warming = s.motion.awaiting_frame.is_some() && !cx.is_reduced_motion();
    let pose = if warming {
        Pose { alpha: 1.0 / 255.0, ..s.motion.pose }
    } else if cx.is_reduced_motion() && s.motion.moving {
        Pose { alpha: s.motion.pose.alpha, ..Pose::OPEN }
    } else { s.motion.pose };
    let curl = (1.0 - pose.y).max(0.0);
    let content_alpha = if warming { 1.0 } else { ((pose.y - 0.14) / 0.55).clamp(0.0, 1.0) };
    let card = col().key(format!("card-{}", s.epoch)).w(CARD_W).padding(22.0).pt(20.0).gap(14.0).items_center()
        .radius(36.0 + 42.0 * curl).continuous_corners()
        // Opaque for now: over the desktop there is nothing of ours to blur, and Windows' Acrylic
        // (`system_material`) needs the `rune/windows-system-material` feature, which does not
        // build at the pinned rev. A translucent fill without it shows the desktop unblurred.
        .fill(p.card_solid)
        .system_material(SystemMaterial::Popover)
        .border(1.0 + curl, if p.dark { rune::Color::WHITE.alpha(0.14 + curl * 0.34) } else { p.rim })
        // Small enough to fade out inside the window's 16 px margin instead of being cut off.
        .box_shadow(Shadow::core_animation(0.0, 1.0, 3.0, ui::INK.alpha(0.12)))
        .box_shadow(Shadow::core_animation(0.0, 4.0 * pose.alpha, 5.0 + 5.0 * pose.alpha, p.shadow))
        .hit()
        .on_hover_change(hover)
        .role("dialog").label(match s.view {
            View::Several => t("popup.multiTitle"),
            _ => s.devices.get(s.active).map_or(String::new(), |d| d.name.clone()),
        })
        .child(body.opacity(content_alpha));
    let anchor = s.motion.anchor;
    let root = col().key("popup-root").w_full().h_full().items_center()
        .origin(anchor.pivot.0, anchor.pivot.1).scale_xy(pose.x, pose.y).opacity(pose.alpha);
    let root = if anchor.above { root.justify_end().pb(anchor.gap) } else { root.pt(anchor.gap) };
    root.child(card)
}

fn animation(s: &PopupState, art: &str) -> El {
    let e = el().key(format!("animation-{art}")).size(ART_W, 150.0);
    match s.animations.iter().find(|(a, _)| *a == art) {
        Some((_, img)) => e.pixels_fit(img.pixels(), SurfaceFit::Fit),
        None => e,
    }
}

/// The batteries as iOS lays them out: each ring under what it measures (the buds under the buds,
/// on the art's left half, the case under the case), its level under it. Marks only where the
/// rings could be mixed up: the buds apart, each with its letter, and the case with its glyph.
fn batteries(d: &Device, p: &Pal) -> El { battery_row(d, ART_W, p) }

/// `batteries` under art `width` wide: the home card lays its levels out the same way.
pub(crate) fn battery_row(d: &Device, width: f32, p: &Pal) -> El {
    if let Some(b) = d.headphone {
        return row().key("batteries").child(battery(&t("battery.max"), Mark::None, "popup.metaCase", b, p));
    }
    let together = matches!((d.left, d.right), (Some(l), Some(r)) if l.charging && r.charging);
    let buds: Vec<El> = match (d.left, d.right) {
        // Both buds charging in the case: one ring for the pair, at the lower level, as iOS has it.
        (Some(l), Some(r)) if together => {
            let pair = Bat { pct: l.pct.min(r.pct), charging: true };
            vec![battery(&d.name, Mark::None, "popup.metaCase", pair, p)]
        }
        _ => [("battery.left", "popup.metaLeft", d.left), ("battery.right", "popup.metaRight", d.right)]
            .into_iter()
            .filter_map(|(name, meta, b)| b.map(|b| battery(&t(name), Mark::Letter, meta, b, p)))
            .collect(),
    };
    let case_mark = if together { Mark::None } else { Mark::Glyph(&ui::CASE) };
    let case = d.case.map(|b| battery(&t("battery.case"), case_mark, "popup.metaCase", b, p));
    let half = |key: &str| row().key(key.to_string()).w(width / 2.0).gap(16.0).center();
    match case {
        Some(case) => row().key("batteries").w(width)
            .child(half("buds").children(buds))
            .child(half("case").child(case)),
        None => row().key("batteries").gap(16.0).children(buds),
    }
}

/// What marks a level: a short letter in a disc (from the language's "L 85%"), a glyph, or nothing.
enum Mark {
    None,
    Letter,
    Glyph(&'static rune::Icon),
}

/// A level template ("L {pct}%", "Sol %{pct}", "Custodia {pct}%") split into its mark and the rest.
fn split_meta(key: &str) -> (String, String) {
    let template = t(key);
    match template.split_once(' ') {
        Some((mark, rest)) if !mark.contains("{pct}") && rest.contains("{pct}") => (mark.to_string(), rest.to_string()),
        _ => (String::new(), template),
    }
}

fn battery(name: &str, mark: Mark, meta: &'static str, b: Bat, p: &Pal) -> El {
    let (word, rest) = split_meta(meta);
    let level = wair_core::locale::fill(&rest, &[("pct", &b.pct.to_string())]);
    let ink = p.ink.alpha(0.9);
    let mark = match mark {
        Mark::None => None,
        Mark::Glyph(glyph) => Some(icon(glyph, 17.0).color(ink)),
        // One letter sits in a disc; a longer word (some languages have no short one) stays text.
        Mark::Letter if word.chars().count() == 1 => Some(el().size(17.0, 17.0).radius(8.5).center().fill(ink)
            .child(label(&word, 10.5, 760.0, p.card_solid))),
        Mark::Letter => Some(label(&word, 13.0, 640.0, p.ink.alpha(0.6))),
    };
    col().key(format!("battery-{name}")).gap(8.0).items_center()
        .role("img").label(format!("{name} {}%{}", b.pct, if b.charging { ", charging" } else { "" }))
        .child(ui::battery_ring(b.pct, b.charging, p))
        .child(row().gap(5.0).center_y().children(mark).child(label(&level, 17.0, 480.0, ink)))
}

fn preview_note(p: &Pal) -> El {
    row().key("preview").h(24.0).px(10.0).radius(12.0).center().fill(ui::amber().alpha(0.16))
        .child(label(&t("popup.preview"), 11.5, 600.0, p.ink.alpha(0.7)))
}

fn open_main_link(p: &Pal) -> El {
    row().key("open-main").h(28.0).px(10.0).radius(14.0).center().hover(p.ink.alpha(0.05))
        .role("button").label(t("popup.openMain")).shortcut_hint("Ctrl+O")
        .on_press(open_main)
        .child(label(&t("popup.openMain"), 13.0, 600.0, ui::blue()))
}

/// A nearby advertisement alone cannot enable connection controls.
fn show_controls(s: &PopupState, address: u64) -> bool {
    matches!(s.view, View::Connected | View::CaseOpen)
        && (!s.live || s.attached.as_ref().is_some_and(|pair| pair.address == address))
}

/// A line that only tells the state; what to do about it is always a button of its own.
fn status(dot: Option<rune::Color>, words: &str, p: &Pal) -> El {
    let mut line = row().key("status").gap(6.0).center_y();
    if let Some(c) = dot {
        line = line.child(el().size(7.0, 7.0).radius(3.5).fill(c));
    }
    line.child(label(words, 13.0, 550.0, p.label2).max_w(ART_W - 16.0).wrap().align(Align::Center))
}

fn connected(p: &Pal) -> El { status(Some(ui::green()), &t("status.connected"), p) }

/// Connecting: the spinner where Connect was, and Cancel under it. The arc is drawn from the
/// clock, which also turns where the overlay skips transform animations.
fn connecting(s: &PopupState, p: &Pal) -> El {
    let title = t("popup.connecting");
    col().key("actions").w_full().gap(8.0).pt(4.0)
        .child(row().key("connect").w_full().h(44.0).radius(22.0).continuous_corners().center().gap(8.0)
            .fill(ui::blue().alpha(0.75)).role("button").label(title.clone()).disabled(true)
            .child(ui::connection_spinner(rune::Color::WHITE, s.spinner_time))
            .child(label(&title, 15.0, 640.0, rune::Color::WHITE)))
        .child(ui::subtle("cancel", &t("popup.cancel"), p).on_press(|s: &mut PopupState| if !again(s) { cancel(s) }))
}

fn disconnect_button(address: u64, p: &Pal) -> El {
    ui::subtle("disconnect", &t("home.disconnect"), p).on_press(move |s: &mut PopupState| {
        // The panel stays, to show the result and offer Connect again.
        let linked = s.attached.as_ref().is_some_and(|d| d.address == address)
            || s.target.as_ref().is_some_and(|d| d.address == address && d.conn == backend::Conn::Connected);
        if s.live && linked && !again(s) {
            crate::command(|c| c.disconnect(address));
        }
    })
}

/// The tray panel without a session: the pair it would connect.
fn offline(s: &PopupState, p: &Pal) -> El {
    let pair = s.target.as_ref();
    let linked = pair.is_some_and(|d| d.conn == backend::Conn::Connected);
    let busy = retry_busy(s);
    let line = if linked { connected(p) } else { status(None, &t("status.notConnected"), p) };
    let c = col().key("offline").w_full().items_center().gap(12.0)
        .child(col().key("head").w_full().gap(3.0).px(6.0).items_center()
            .child(text(pair.map_or("AirPods", |d| d.name.as_str()).to_string())
                .font(TextStyle::new(24.0, 760.0)).color(p.ink.alpha(0.96)).align(Align::Center).wrap())
            .child(line))
        .child(animation(s, pair.map_or("pro", |d| art_of(d.model.art))));
    let Some(pair) = pair else { return c };
    let address = pair.address;
    if linked {
        // An adapter AAP cannot use: Windows' link alone is the connection.
        return c.child(disconnect_button(address, p));
    }
    if busy {
        return c.child(connecting(s, p));
    }
    c.child(col().key("actions").w_full().pt(4.0)
        .child(ui::primary("connect", &t("popup.connect"), false).on_press(move |s: &mut PopupState, tx: &mut Tx| {
            if !s.live || !s.quick || s.attached.is_some() || retry_busy(s)
                || s.target.as_ref().map(|d| d.address) != Some(address) || again(s) { return; }
            // Bridge the delay before the backend reports Connecting.
            s.pending = Some(Instant::now() + Duration::from_secs(1));
            crate::command(|core| core.connect(address));
            tx.wake_after(Duration::ZERO);
        })))
}

fn device(s: &PopupState, p: &Pal) -> El {
    let Some(d) = s.devices.get(s.active) else { return offline(s, p) };
    let quick = s.quick || s.motion.tray_exit;
    let line = match s.view {
        View::Connected => Some(connected(p)),
        View::CaseOpen if show_controls(s, d.address) => Some(status(None, &t("popup.caseOpen"), p)),
        View::Offer | View::Connecting => {
            Some(status(None, &t(if s.ask { "status.notConnected" } else { "status.elsewhere" }), p))
        }
        _ => None,
    };
    let mut c = col().key("device").w_full().gap(12.0).items_center()
        .child(col().key("head").w_full().gap(3.0).px(6.0).items_center()
            .child(text(d.name.clone()).font(TextStyle::new(24.0, 760.0)).color(p.ink.alpha(0.96)).align(Align::Center).wrap())
            .children(line))
        .child(animation(s, d.art));
    if s.preview {
        c = c.child(preview_note(p));
    }
    c = c.child(batteries(d, p));
    match s.view {
        _ if show_controls(s, d.address) => {
            c = c.child(controls(s, d, p));
            if quick {
                c = c.child(disconnect_button(d.address, p));
            }
        }
        View::Offer => {
            let index = s.active;
            c = c.child(col().key("actions").w_full().gap(8.0).pt(4.0)
                .child(ui::primary("connect", &t("popup.connect"), false)
                    .on_press(move |s: &mut PopupState, tx: &mut Tx| connect(s, index, tx)))
                .child(ui::subtle("not-now", &t("popup.notNow"), p).on_press(dismiss)));
        }
        View::Connecting => {
            if d.take_out {
                c = c.child(text(t("popup.takeOut")).font(TextStyle::new(13.0, 550.0)).color(p.ink.alpha(0.75))
                    .wrap().align(Align::Center).w(250.0));
            }
            c = c.child(connecting(s, p));
        }
        _ => {}
    }
    c
}

/// Either ear is enough. While wear reports are unavailable, only two charging
/// buds are conclusive. Over-ear models do not report left/right wear.
fn needs_wear(d: &Device, live: Option<&backend::Live>) -> bool {
    if d.art == "max" { return false; }
    if let Some(live) = live {
        if live.buds_in_case { return true; }
        match (live.left_in_ear, live.right_in_ear) {
            (Some(true), _) | (_, Some(true)) => return false,
            (Some(false), Some(false)) => return true,
            _ => {}
        }
    }
    [d.left, d.right].iter().all(|b| b.is_some_and(|b| b.charging))
}

fn controls(s: &PopupState, d: &Device, p: &Pal) -> El {
    let address = d.address;
    use wair_core::settings::Capabilities;
    let simulated = !s.live;
    let volume = if simulated { Some(42) } else { s.volume.filter(|_| s.attached.as_ref().is_some_and(|d| d.address == address)) };
    let mut line = row().key("volume").w_full().h(32.0).center_y().gap(8.0);
    if let Some(value) = volume {
        let title = tf("mixer.volume", &[("name", "Windows")]);
        line = line.child(crate::pages::volume_slider(&title, value, move |s: &mut PopupState, v, done| {
            if simulated || !s.live || s.attached.as_ref().map(|d| d.address) != Some(address) { return; }
            s.dragging = !done;
            if s.volume != Some(v) {
                s.volume = wair_win::audio::master_volume(Some(v)).ok();
            }
        }));
    } else {
        line = line.child(el().grow(1.0).h(6.0).radius(3.0).fill(p.subtle));
    }
    let pct = volume.map_or_else(|| "—".to_string(), |v| format!("{v}%"));
    let mut c = col().key("controls").w_full().gap(10.0)
        .child(line.child(label(&pct, 14.0, 620.0, p.ink).w(44.0).align(Align::End)));
    let live = s.controls.as_ref().filter(|_| !simulated && s.attached.as_ref().is_some_and(|a| a.address == address));
    let locked = needs_wear(d, live);
    let (enabled, selected) = if simulated {
        (crate::MODES.to_vec(), Some(crate::ListeningMode::Transparency))
    } else if let Some(live) = live.filter(|l| l.caps.has(Capabilities::LISTENING_MODE)) {
        (crate::available_modes(live.caps), live.listening_mode)
    } else {
        (Vec::new(), None)
    };
    let width = ART_W / crate::MODES.len() as f32;
    let buttons = crate::MODES.into_iter().map(|(mode, key)| {
        let supported = enabled.iter().any(|&(m, _)| m == mode);
        let allowed = supported && !locked;
        let on = selected == Some(mode);
        let title = t(key);
        let tint = if !supported && !locked { p.ink.alpha(0.3) } else if on { ui::blue() } else { p.ink.alpha(0.75) };
        let button = col().key(key).w(width).items_center().gap(5.0)
            .role("radio").checked(on).disabled(!allowed).label(title.clone());
        let button = if !allowed { button } else {
            button.on_press(move |s: &mut PopupState| {
                if simulated || !s.live || s.attached.as_ref().map(|d| d.address) != Some(address) { return; }
                let Some(device) = s.devices.get(s.active) else { return };
                if device.address != address || needs_wear(device, s.controls.as_ref()) { return; }
                if let Some(live) = s.controls.as_mut() { live.listening_mode = Some(mode); }
                crate::command(|c| c.command("listening mode", move |session| {
                    session.address() != address || session.set_listening_mode(mode)
                }));
            })
        };
        button.child(el().size(42.0, 42.0).radius(21.0).center()
                .fill(if on { ui::blue().alpha(0.16) } else { p.subtle })
                .hover(tint.alpha(0.21)).child(icon(crate::mode_icon(mode), 20.0).color(tint)))
            .child(label(&title, 11.5, 560.0, tint).w(width - 3.0).wrap_anywhere().align(Align::Center))
    });
    let modes = row().key("listening").w_full().justify_center().items_start().children(buttons);
    if locked {
        c = c.child(col().key("wear-lock").w_full()
            .child(modes.opacity(0.28))
            .child(row().absolute(0.0, 0.0).w_full().h_full().center().hit()
                .child(row().h(32.0).px(16.0).radius(16.0).center()
                    .fill(p.card_solid).border(1.0, p.rim)
                    .child(label(&t("popup.wearRequired"), 14.0, 640.0, p.ink)))));
    } else {
        c = c.child(modes);
    }
    c
}

fn battery_meta(d: &Device) -> String {
    if let Some(b) = d.headphone {
        return format!("{}%", b.pct);
    }
    [("popup.metaLeft", d.left), ("popup.metaRight", d.right), ("popup.metaCase", d.case)].iter()
        .filter_map(|(k, b)| b.map(|b| tf(k, &[("pct", &b.pct.to_string())])))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn several(s: &PopupState, p: &Pal) -> El {
    let count = match s.devices.len() {
        2 => t("popup.multiSubTwo"),
        3 => t("popup.multiSubThree"),
        n => tf("popup.multiSubOther", &[("count", &n.to_string())]),
    };
    let picks = s.devices.iter().enumerate().map(|(i, d)| {
        let glyph = if d.art == "max" { &ui::HEADPHONES } else { &ui::PAIR };
        row().key(format!("pick-{i}")).w_full().h(62.0).px(12.0).gap(12.0).center_y()
            .radius(18.0).continuous_corners().fill(p.subtle).hover(p.ink.alpha(0.05))
            .role("button").label(format!("{}, {}", d.name, battery_meta(d)))
            .on_press(move |s: &mut PopupState, tx: &mut Tx| connect(s, i, tx))
            .child(el().size(40.0, 40.0).radius(12.0).continuous_corners().center().fill(ui::blue().alpha(0.13))
                .child(icon(glyph, 22.0).color(ui::blue())))
            .child(col().grow(1.0).gap(2.0)
                .child(label(&d.name, 15.0, 620.0, p.ink.alpha(0.92)))
                .child(label(&battery_meta(d), 12.0, 500.0, p.ink.alpha(0.55))))
            .child(icon(&ui::CHEVRON, 16.0).color(p.ink.alpha(0.35)))
    });
    col().key("several").w_full().gap(12.0)
        .child(col().gap(4.0).px(4.0)
            .child(label(&t("popup.multiTitle"), 19.0, 680.0, p.ink.alpha(0.94)))
            .child(label(&count, 13.0, 520.0, p.ink.alpha(0.6))))
        .child(col().key("picks").w_full().gap(6.0).children(picks))
        .child(ui::subtle("not-now", &t("popup.notNow"), p).on_press(dismiss))
        .child(row().w_full().center().child(open_main_link(p)))
}

fn failed(s: &PopupState, p: &Pal) -> El {
    let body = if s.devices.get(s.active).is_some_and(|d| d.take_out) { "popup.takeOut" } else { "popup.failedBody" };
    col().key("failed").w_full().gap(12.0).items_center().pt(18.0)
        .child(el().size(60.0, 60.0).radius(30.0).center().fill(ui::amber().alpha(0.18))
            .child(icon(&ui::WARNING, 30.0).color(ui::amber())))
        .child(label(&t("popup.failedTitle"), 19.0, 680.0, p.ink.alpha(0.94)))
        .child(text(t(body))
            .font(TextStyle::new(13.0, 500.0)).color(p.ink.alpha(0.6)).wrap().align(Align::Center).w(250.0))
        .child(col().key("actions").w_full().gap(8.0).pt(6.0)
            .child(ui::primary("retry", &t("popup.tryAgain"), false)
                .on_press(|s: &mut PopupState, tx: &mut Tx| connect(s, s.active, tx)))
            .child(ui::subtle("not-now", &t("popup.notNow"), p).on_press(dismiss)))
}

// ---- headless scenes (`--window "wair-pods popup" --scene NAME`) -------------------------------

pub type Scene = (&'static str, fn(&mut PopupState));

/// A demo's first state for a still picture (the README's): without the "simulated batteries" note.
fn still(s: &mut PopupState, demo: Demo) {
    apply(s, demo);
    s.motion.pose = Pose::OPEN;
    s.preview = false;
}

fn offline_scene(s: &mut PopupState, conn: backend::Conn) {
    still(s, Demo::Nearby);
    s.devices.clear();
    s.target = crate::demo_state().snap.pairs.into_iter().next().map(|mut p| {
        p.conn = conn;
        p
    });
}

pub const SCENES: &[Scene] = &[
    ("case-open", |s| still(s, Demo::CaseOpen)),
    ("nearby", |s| still(s, Demo::Nearby)),
    ("connecting", |s| { still(s, Demo::Nearby); s.view = View::Connecting; }),
    ("connecting-case", |s| { still(s, Demo::Nearby); s.view = View::Connecting; s.devices[0].take_out = true; }),
    ("failed-case", |s| { still(s, Demo::Fails); s.view = View::Failed; s.devices[0].take_out = true; }),
    ("offline", |s| offline_scene(s, backend::Conn::NotConnected)),
    ("reconnect", |s| offline_scene(s, backend::Conn::Connecting)),
    ("linked", |s| offline_scene(s, backend::Conn::Connected)),
    ("nearby-exit", |s| {
        still(s, Demo::Nearby);
        s.motion = CardMotion { from: Pose::OPEN, pose: Pose::OPEN, moving: true, ..Default::default() };
    }),
    ("tray-enter", |s| {
        still(s, Demo::Nearby);
        s.quick = true;
        s.view = View::Connected;
        s.motion = CardMotion { opening: true, moving: true, ..Default::default() };
    }),
    ("tray-exit", |s| {
        still(s, Demo::Nearby);
        s.view = View::Connected;
        s.motion = CardMotion { from: Pose::OPEN, pose: Pose::OPEN, moving: true, tray_exit: true, ..Default::default() };
    }),
    ("quick", |s| { still(s, Demo::Nearby); s.quick = true; s.view = View::Connected; }),
    ("connected", |s| { still(s, Demo::Nearby); s.view = View::Connected; }),
    ("failed", |s| { still(s, Demo::Fails); s.view = View::Failed; }),
    ("several", |s| still(s, Demo::Several)),
    ("max", |s| still(s, Demo::NearbyMax)),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_lid_cycle_never_promotes_a_windows_link_to_success() {
        let mut snap = crate::demo_state().snap;
        snap.prefs.ask_before_connect = true;
        let pair = &snap.pairs[0];
        let address = pair.address;
        snap.offers.push(wair_core::nearby::NearbyOffer {
            address, name: pair.name.clone(), model: pair.model,
            batteries: Default::default(), state: OfferState::Connected, take_out: false,
        });
        let mut s = PopupState::default();
        let mut tx = Tx::default();
        snap.attached = None;
        live_update(&snap)(&mut s, &mut tx);
        assert_eq!(s.view, View::Offer);
        snap.attached = Some(address);
        snap.case = Some((wair_core::nearby::CaseAdvertisement {
            address, name: pair.name.clone(), model: pair.model,
            batteries: Default::default(), lid_open: true, bud_in_case: true,
        }, 1));
        live_update(&snap)(&mut s, &mut tx);
        assert_eq!(s.view, View::Batteries);
        assert!(!show_controls(&s, address));
        assert!(s.close_at.is_some());
        snap.case = None;
        live_update(&snap)(&mut s, &mut tx);
        assert!(!s.motion.opening);
        assert!(s.shown.is_empty());
        assert!(!show_controls(&s, address));
    }

    #[test]
    fn only_requested_or_automatic_attachments_show_success() {
        for (auto, manual) in [(false, false), (false, true), (true, false)] {
            let mut snap = crate::demo_state().snap;
            snap.prefs.connect_on_open = auto;
            snap.manual_attachment = manual;
            let mut s = PopupState::default();
            let mut tx = Tx::default();
            live_update(&snap)(&mut s, &mut tx);
            assert_eq!(s.motion.opening, auto || manual);
            if auto || manual {
                assert_eq!(s.view, View::Connected);
                let deadline = s.close_at.unwrap();
                snap.manual_attachment = false;
                live_update(&snap)(&mut s, &mut tx);
                assert_eq!(s.close_at, Some(deadline));
                assert!(show_controls(&s, snap.attached.unwrap()));
            }
        }
    }

    fn offer_snapshot(state: OfferState) -> Snapshot {
        let mut snap = crate::demo_state().snap;
        snap.attached = None;
        snap.live = None;
        let pair = &snap.pairs[0];
        snap.offers = vec![wair_core::nearby::NearbyOffer {
            address: pair.address, name: pair.name.clone(), model: pair.model,
            batteries: Default::default(), state, take_out: false,
        }];
        snap
    }

    #[test]
    fn windows_own_link_is_a_success_and_connect_never_shows() {
        let (mut s, mut tx) = (PopupState::default(), Tx::default());
        let mut snap = offer_snapshot(OfferState::Offer);
        live_update(&snap)(&mut s, &mut tx);
        assert_eq!((s.view, s.held), (View::Batteries, Some(View::Offer)));
        assert!(s.close_at.is_none());
        snap.offers[0].state = OfferState::Connected;
        live_update(&snap)(&mut s, &mut tx);
        assert_eq!((s.view, s.held, s.reveal_at), (View::Connected, None, None));
        // The session attaches and the offer goes: the same card stays, with its controls.
        let epoch = s.epoch;
        snap.attached = Some(snap.offers[0].address);
        snap.offers.clear();
        live_update(&snap)(&mut s, &mut tx);
        assert_eq!((s.view, s.epoch), (View::Connected, epoch));
        assert!(s.motion.opening && s.close_at.is_some());
        assert!(show_controls(&s, snap.attached.unwrap()));
    }

    #[test]
    fn an_offer_shows_its_buttons_when_windows_connects_nothing() {
        let (mut s, mut tx) = (PopupState::default(), Tx::default());
        let snap = offer_snapshot(OfferState::Offer);
        live_update(&snap)(&mut s, &mut tx);
        let due = s.reveal_at.unwrap();
        live_update(&snap)(&mut s, &mut tx);
        assert_eq!(s.reveal_at, Some(due));
        s.reveal_at = Some(Instant::now());
        poll(&mut s, 0.0, &mut tx);
        assert_eq!((s.view, s.held), (View::Offer, None));
        // Later snapshots keep them.
        s.offer_since = s.offer_since.take().map(|(a, at)| (a, at.checked_sub(REVEAL_AFTER).unwrap()));
        live_update(&snap)(&mut s, &mut tx);
        assert_eq!(s.view, View::Offer);
        // Not now hides it.
        dismiss(&mut s, &mut tx);
        assert!(!s.motion.opening && s.shown.is_empty());
    }

    #[test]
    fn asking_shows_connect_at_once() {
        let (mut s, mut tx) = (PopupState::default(), Tx::default());
        let mut snap = offer_snapshot(OfferState::Connected);
        snap.prefs.ask_before_connect = true;
        live_update(&snap)(&mut s, &mut tx);
        assert_eq!((s.view, s.held), (View::Offer, None));
        assert!(s.ask);
    }

    #[test]
    fn the_pointer_over_a_card_holds_it_open() {
        let (mut s, mut tx) = (PopupState::default(), Tx::default());
        start(&mut s, Demo::CaseOpen, &mut tx);
        hover(&mut s, true, &mut tx);
        s.close_at = Some(Instant::now());
        poll(&mut s, 0.0, &mut tx);
        assert!(s.close_at.is_some() && s.motion.opening);
        hover(&mut s, false, &mut tx);
        assert!(s.close_at.unwrap() > Instant::now() + Duration::from_secs(2));
        s.close_at = Some(Instant::now());
        poll(&mut s, 0.0, &mut tx);
        assert!(s.close_at.is_none() && !s.motion.opening);
    }

    #[test]
    fn a_double_click_does_not_press_the_next_button() {
        let mut s = PopupState::default();
        assert!(!again(&mut s));
        assert!(again(&mut s));
        s.pressed = Instant::now().checked_sub(DOUBLE_CLICK);
        assert!(!again(&mut s));
    }

    #[test]
    fn show_connect_immediately_and_keep_it_during_lid_close() {
        for view in [View::Offer, View::Several] {
            let mut s = PopupState::default();
            let mut tx = Tx::default();
            let devices = if view == View::Several { vec![pro3(), four()] } else { vec![pro3()] };
            present_card(&mut s, &mut tx, devices, view, 0, false);
            assert_eq!(s.view, view);
            assert!(s.close_at.is_none());
            poll(&mut s, 0.0, &mut tx);
            poll(&mut s, 0.1, &mut tx);
            hide_live_card(&mut s, &mut tx);
            for clock in [0.12, 0.2, 0.35] {
                poll(&mut s, clock, &mut tx);
                assert_eq!(s.view, view);
                assert!(!show_controls(&s, 1));
            }
            assert_eq!(s.motion.pose, Pose::CLOSED);
        }
    }

    #[test]
    fn auto_open_is_busy_immediately_and_follows_the_worker() {
        let mut s = PopupState::default();
        let mut tx = Tx::default();
        present_card(&mut s, &mut tx, vec![pro3()], View::Offer, 0, true);
        assert_eq!(s.view, View::Connecting);
        assert!(spinning(&s));
        present_card(&mut s, &mut tx, vec![pro3()], View::Connecting, 0, true);
        assert!(s.auto_pending_until.is_none());
        present_card(&mut s, &mut tx, vec![pro3()], View::Offer, 0, true);
        assert_eq!(s.view, View::Offer);
        present_card(&mut s, &mut tx, vec![pro3()], View::Failed, 0, true);
        assert_eq!(s.view, View::Failed);
    }

    #[test]
    fn closing_during_auto_start_keeps_the_connecting_card() {
        let mut s = PopupState::default();
        let mut tx = Tx::default();
        present_card(&mut s, &mut tx, vec![pro3()], View::Offer, 0, true);
        hide_live_card(&mut s, &mut tx);
        assert!(s.auto_pending_until.is_none());
        assert_eq!(s.view, View::Connecting);
        assert!(!show_controls(&s, 1));
    }

    #[test]
    fn controls_require_the_displayed_pair_to_be_attached() {
        let mut s = PopupState { live: true, ..Default::default() };
        for view in [View::Connected, View::CaseOpen] {
            s.view = view;
            s.attached = None;
            assert!(!show_controls(&s, 1));
            let mut pair = pro3();
            pair.address = 1;
            s.attached = Some(pair);
            assert!(!show_controls(&s, 2));
            assert!(show_controls(&s, 1));
        }
    }

    #[test]
    fn tray_origin_tracks_the_icon_even_when_the_panel_is_clamped() {
        for (x, y) in [(32.0, 1060.0), (900.0, 1060.0), (1904.0, 1060.0), (1650.0, 888.0), (500.0, 20.0)] {
            let ((left, top), anchor) = place_at_icon((x, y), 10.0, [0.0, 40.0, 1920.0, 1040.0]);
            assert!((left + WINDOW.0 * anchor.pivot.0 - x).abs() < 0.01);
            assert!((top + WINDOW.1 * anchor.pivot.1 - y).abs() < 0.01);
            assert!(left >= 0.0 && left + WINDOW.0 <= 1920.0);
            if anchor.above {
                assert!(top + WINDOW.1 - anchor.gap <= 1032.0);
            } else {
                assert!(top + anchor.gap >= 48.0);
            }
        }
    }

    #[test]
    fn rapid_manual_lid_cycles_keep_one_offer_and_end_hidden() {
        let mut s = PopupState::default();
        let mut tx = Tx::default();
        let mut snap = crate::demo_state().snap;
        snap.prefs.ask_before_connect = true;
        snap.attached = None;
        snap.live = None;
        let pair = &snap.pairs[0];
        let offer = wair_core::nearby::NearbyOffer {
            address: pair.address, name: pair.name.clone(), model: pair.model,
            batteries: Default::default(), state: OfferState::Offer, take_out: false,
        };
        for i in 0..1000 {
            let clock = i as f64 * 0.3;
            snap.offers.push(offer.clone());
            live_update(&snap)(&mut s, &mut tx);
            let epoch = s.epoch;
            live_update(&snap)(&mut s, &mut tx);
            assert_eq!(s.epoch, epoch);
            assert_eq!(s.view, View::Offer);
            assert!(s.motion.opening && !spinning(&s));
            poll(&mut s, clock, &mut tx);
            poll(&mut s, clock + 0.02 * (i % 7) as f64, &mut tx);
            snap.offers.clear();
            live_update(&snap)(&mut s, &mut tx);
            poll(&mut s, clock + 0.15, &mut tx);
            poll(&mut s, clock + 0.17 + 0.02 * (i % 7) as f64, &mut tx);
            assert!(s.shown.is_empty() && !s.motion.opening);
            assert!(!show_controls(&s, offer.address));
            assert!((0.0..=1.0).contains(&s.motion.pose.alpha));
        }
        poll(&mut s, 301.0, &mut tx);
        assert_eq!(s.motion.pose, Pose::CLOSED);
        assert!(!s.motion.moving);
    }

    #[test]
    fn cold_show_does_not_spend_the_spring_while_waiting_for_the_gpu() {
        let mut motion = CardMotion::default();
        let mut tx = Tx::default();
        motion.target(true, &mut tx);
        let ticket = Instant::now();
        motion.awaiting_frame = Some(ticket);
        for clock in [0.0, 0.3, 0.8] {
            motion.step(clock, &mut tx);
            assert_eq!(motion.pose, Pose::CLOSED);
            assert_eq!(motion.start, None);
        }
        motion.frame_ready(ticket, &mut tx);
        motion.step(0.81, &mut tx);
        motion.step(0.87, &mut tx);
        assert!(motion.pose.y > Pose::CLOSED.y && motion.pose.y < 1.0);
        motion.step(1.0, &mut tx);
        assert!(motion.pose.y > 1.0);
        motion.step(1.17, &mut tx);
        assert_eq!(motion.pose, Pose::OPEN);
    }

    #[test]
    fn late_or_missing_frame_feedback_cannot_stall_a_new_opening() {
        let mut motion = CardMotion::default();
        let mut tx = Tx::default();
        let now = Instant::now();
        let old = now - Duration::from_millis(10);
        motion.target(true, &mut tx);
        motion.awaiting_frame = Some(old);
        motion.target(false, &mut tx);
        assert!(motion.awaiting_frame.is_none());
        motion.target(true, &mut tx);
        motion.awaiting_frame = Some(now);
        motion.frame_ready(old, &mut tx);
        assert_eq!(motion.awaiting_frame, Some(now));
        motion.awaiting_frame = Some(now - Duration::from_secs(3));
        motion.step(3.0, &mut tx);
        motion.step(3.36, &mut tx);
        assert_eq!(motion.pose, Pose::OPEN);
    }

    #[test]
    fn lid_animation_uses_original_durations() {
        let mut s = PopupState::default();
        let mut tx = Tx::default();
        present_card(&mut s, &mut tx, vec![pro3()], View::Offer, 0, false);
        poll(&mut s, 0.0, &mut tx);
        assert_eq!(s.motion.pose.alpha, 0.0);
        poll(&mut s, 0.359, &mut tx);
        assert!(s.motion.moving);
        poll(&mut s, 0.360, &mut tx);
        assert_eq!(s.motion.pose, Pose::OPEN);
        assert!(!s.motion.moving);
        hide_live_card(&mut s, &mut tx);
        poll(&mut s, 1.0, &mut tx);
        poll(&mut s, 1.189, &mut tx);
        assert!(s.motion.moving);
        poll(&mut s, 1.190, &mut tx);
        assert_eq!(s.motion.pose, Pose::CLOSED);
        assert!(!s.motion.moving);
    }

    #[test]
    fn spring_settles_and_reverses_from_the_displayed_pose() {
        let mut motion = CardMotion::default();
        let mut tx = Tx::default();
        motion.target(true, &mut tx);
        motion.step(0.0, &mut tx);
        motion.step(0.19, &mut tx);
        assert!(motion.pose.y > motion.pose.x && motion.pose.y < 1.06);
        motion.step(0.46, &mut tx);
        assert_eq!(motion.pose, Pose::OPEN);
        assert!(!motion.moving);
        motion.target(false, &mut tx);
        motion.step(0.5, &mut tx);
        motion.step(0.65, &mut tx);
        let partial = motion.pose;
        assert!(partial.alpha > 0.0 && partial.alpha < 1.0);
        motion.target(true, &mut tx);
        motion.step(0.66, &mut tx);
        assert!((motion.pose.x - partial.x).abs() < 0.001);
        assert_eq!(motion.pose.alpha, partial.alpha);
        motion.step(1.2, &mut tx);
        assert_eq!(motion.pose, Pose::OPEN);
        motion.target(false, &mut tx);
        motion.step(1.3, &mut tx);
        motion.step(1.53, &mut tx);
        assert_eq!(motion.pose, Pose::CLOSED);
        assert!(!motion.moving);
    }

    #[test]
    fn tray_press_leaves_dismissal_to_activation() {
        let mut click = OutsideClick::default();
        let now = Instant::now();
        let rect = [-60, 900, 24, 24];
        assert!(!click.should_close(now, Some(Button::Left), || true, || Some(tray_contains(rect, (-55, 910)))));
        assert!(!click.should_close(now + Duration::from_secs(1), None, || false, || None));
        assert!(click.should_close(now + Duration::from_secs(2), Some(Button::Left), || true,
            || Some(tray_contains(rect, (-36, 910)))));
    }

    #[test]
    fn missing_tray_bounds_wait_for_release_and_allow_outside_dismissal() {
        let mut click = OutsideClick::default();
        let now = Instant::now();
        assert!(!click.should_close(now, Some(Button::Left), || true, || None));
        let released = now + Duration::from_secs(2);
        assert!(!click.should_close(released, None, || false, || None));
        assert!(click.should_close(released + Duration::from_millis(100), None, || false, || None));
    }

    #[test]
    fn listening_lock_follows_wear_and_charging() {
        let mut live = backend::Live::default();
        assert!(needs_wear(&pro3_in_case(), None));
        assert!(!needs_wear(&pro3(), Some(&live)));
        live.buds_in_case = true;
        assert!(needs_wear(&pro3(), Some(&live)));
        live.buds_in_case = false;
        live.left_in_ear = Some(false);
        live.right_in_ear = Some(false);
        assert!(needs_wear(&pro3(), Some(&live)));
        assert!(!needs_wear(&max(), Some(&live)));
        live.left_in_ear = Some(true);
        assert!(!needs_wear(&pro3_in_case(), Some(&live)));
        live.left_in_ear = Some(false);
        live.right_in_ear = Some(true);
        assert!(!needs_wear(&pro3(), Some(&live)));
    }

    #[test]
    fn cancelling_from_the_busy_button_stops_the_offer_or_tray_spinner() {
        let mut s = PopupState::default();
        let mut tx = Tx::default();
        start(&mut s, Demo::Nearby, &mut tx);
        connect(&mut s, 0, &mut tx);
        cancel(&mut s);
        assert_eq!(s.view, View::Offer);
        assert!(s.connect_at.is_none() && !spinning(&s));
        s.quick = true;
        s.view = View::Connected;
        s.devices.clear();
        s.pending = Some(Instant::now() + Duration::from_secs(1));
        assert!(spinning(&s));
        cancel(&mut s);
        assert!(s.quick && !retry_busy(&s) && !spinning(&s));
    }

    #[test]
    fn spinner_advances_only_while_connecting() {
        let mut s = PopupState::default();
        let mut tx = Tx::default();
        start(&mut s, Demo::Nearby, &mut tx);
        connect(&mut s, 0, &mut tx);
        assert!(poll(&mut s, 0.25, &mut tx));
        assert_eq!(s.spinner_time, 0.25);
        assert!(poll(&mut s, 0.5, &mut tx));
        assert_eq!(s.spinner_time, 0.5);
        cancel(&mut s);
        assert!(!spinning(&s));
        s.quick = true;
        s.devices.clear();
        s.pending = Some(Instant::now());
        assert!(spinning(&s));
        s.quick = false;
        poll(&mut s, 0.6, &mut tx);
        assert!(!retry_busy(&s));
    }

    #[test]
    fn success_reuses_offer_and_closes_on_its_own() {
        let mut s = PopupState::default();
        let mut tx = Tx::default();
        start(&mut s, Demo::Nearby, &mut tx);
        let epoch = s.epoch;
        connect(&mut s, 0, &mut tx);
        s.connect_at = Some(Instant::now());
        let before = Instant::now();
        poll(&mut s, 0.0, &mut tx);
        assert_eq!(s.view, View::Connected);
        assert_eq!(s.epoch, epoch);
        let deadline = s.close_at.unwrap();
        assert!(deadline >= before + SHOWN_FOR);
        assert!(deadline <= Instant::now() + SHOWN_FOR);
        s.close_at = Some(Instant::now());
        s.dragging = true;
        poll(&mut s, 0.0, &mut tx);
        assert!(s.close_at.is_some());
        s.dragging = false;
        poll(&mut s, 0.0, &mut tx);
        assert!(s.close_at.is_none());
    }

    #[test]
    fn failed_offer_keeps_retry_available() {
        let mut s = PopupState::default();
        let mut tx = Tx::default();
        start(&mut s, Demo::Fails, &mut tx);
        connect(&mut s, 0, &mut tx);
        s.connect_at = Some(Instant::now());
        poll(&mut s, 0.0, &mut tx);
        assert_eq!(s.view, View::Failed);
        assert!(s.close_at.is_none());
    }
}
