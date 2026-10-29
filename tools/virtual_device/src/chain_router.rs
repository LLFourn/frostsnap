//! The sim's model of a daisy chain whose membership IS device power (sim-12 + sim-13).
//!
//! sim-10 wired a FIXED chain: device i's downstream was hard-crossed to device i+1's
//! upstream. sim-12 made the wiring a runtime CONFIG — an ordered list of device indices —
//! so the chain can be reordered and any device can connect independently. sim-13 adds the
//! load-bearing rule: **a device is powered iff it is in the chain.** The router therefore
//! OWNS one [`DeviceSlot`] per device — everything that must survive a power-cycle (the
//! stable screen/touch peripherals, the device-side link channels, and the preserved flash)
//! — and the order is literally the set of powered devices. There is no separate "is it
//! connected" vs "is it powered": they are the same fact, so they cannot disagree.
//!
//! A forwarding thread shuttles bytes along the CURRENT order each tick — coordinator <->
//! head.upstream, then each adjacent `prev.downstream <-> next.upstream`. Reconfiguring
//! ([`ChainRouter::set_chain`]) diffs membership: a device dropped from the order is POWERED
//! OFF (its thread stops, RAM gone, flash kept, screen darkened); a device added to the
//! order is POWERED ON (a fresh loop boots from the preserved flash, wired to the same
//! stable peripherals); a pure reorder leaves every thread running. The re-cable is
//! SURGICAL: only the links whose neighbor actually changed are reset, and the coordinator
//! USB port is re-enumerated only when the HEAD device changes — so disconnecting a tail or
//! middle device leaves the untouched devices (the head especially) running and registered,
//! exactly as real hardware hot-plug does (driven by each device's downstream-detect).
//! Nothing message-level changes — this is a byte-transport + power leaf; the
//! `frostsnap_embedded` relay is unchanged and simply runs over whatever topology the
//! router currently presents.

use crate::display::SharedFramebuffer;
use crate::factory::{SimFactory, SimHardware};
use crate::firmware::FirmwareDigestCell;
use crate::flash::RamFlash;
use crate::identity::DeviceIdentityCell;
use crate::observation::SimObservation;
use crate::serial::{pipe, ByteChannel, HostEnd, LinkGate};
use crate::thread::{spawn_device_thread, DeviceHandles, DeviceThread, FrameSink};
use crate::touch::TouchQueue;
use crate::virtual_serial::PortConnection;
use frostsnap_comms::Sha256Digest;
use frostsnap_core::DeviceId;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How often the forwarding loop shuttles bytes. Tight, so the chain's hop-by-hop
/// magic-byte handshake (~100 ms cadence on the coordinator) is never starved by the
/// router adding latency between devices.
const TICK: Duration = Duration::from_millis(1);

/// How long the coordinator port is held down when the HEAD device changes. The USB port is
/// bound to the head's upstream, so swapping the head is modelled as unplugging the port and
/// plugging the new head in: the coordinator re-enumerates from that device. Long enough that
/// the coordinator's port poll observes the gap. (Non-head changes don't pulse — see
/// [`ChainRouter::set_chain`].)
const RECABLE_DOWN: Duration = Duration::from_millis(150);

/// The per-device build inputs that don't change across power-cycles. The router turns each
/// into a [`DeviceSlot`] (allocating that device's stable peripherals + links) and boots it.
pub struct SlotSpec {
    pub seed: u64,
    pub factory: SimFactory,
    pub digest: Sha256Digest,
    pub on_frame: FrameSink,
}

/// What [`ChainRouter::pocket_fleet`] hands over: every device's durable state under the
/// index it had, and the indices that were chained, head first.
#[derive(Debug)]
pub struct PocketedFleet {
    pub devices: Vec<(usize, crate::DeviceSavedState)>,
    pub chain: Vec<usize>,
}

/// The router-side endpoints for one device: the host ends of its upstream and downstream
/// links (the slot holds the matching device-side `PipeByteIo`s — clones of the same
/// `Arc`-backed channels), plus the downstream-detect flag the router drives (true iff the
/// device has a successor in the current order). The device thread reads the same flag.
struct DeviceLink {
    up: HostEnd,
    down: HostEnd,
    downstream_present: LinkGate,
}

/// One device's power state. ON owns the running thread; OFF holds the preserved flash
/// (NVS). Exactly one is present — chain membership and power are the same fact.
enum Power {
    On(DeviceThread),
    Off(RamFlash),
}

/// Everything for one device that SURVIVES a power-cycle. The [`DeviceHandles`] (screen,
/// touch surface, link channels, frame sink) are STABLE — handed unchanged to each
/// freshly-spawned thread, so the long-lived `SimDevice` handles keep driving
/// whatever thread is powered; the flash is PRESERVED across the cycle; only the loop/UI/RAM
/// is volatile (rebuilt each power-on). The device id lives in the flash header, so it
/// survives a power-cycle and changes when an erase wipes that header — hence the
/// [`DeviceIdentityCell`] rather than a captured value.
struct DeviceSlot {
    hardware: SimHardware,
    /// The device's single firmware-identity record (see [`FirmwareDigestCell`]);
    /// shared with whatever thread is powered, and settable from outside at any
    /// time — the next announce reports it.
    digest: FirmwareDigestCell,
    handles: DeviceHandles,
    /// The device's LIVE identity (see [`DeviceIdentityCell`]): every boot publishes
    /// into it, so an erase — which re-inits the flash header in place — is reflected
    /// here rather than leaving the slot labelling a wiped device as its old self.
    identity: DeviceIdentityCell,
    power: Power,
}

impl DeviceSlot {
    /// This slot's identity as of its latest boot. Published before the spawn returns,
    /// so a slot always has one.
    fn live_identity(&self) -> DeviceId {
        self.identity
            .get()
            .expect("a spawned slot has published its identity")
    }

    /// Power on: drain any touches queued while off, then spawn a fresh loop wired to the
    /// stable handles and booting from the preserved flash. No-op if already on.
    fn power_on(&mut self) {
        let flash = match std::mem::replace(&mut self.power, Power::Off(RamFlash::new())) {
            Power::Off(flash) => flash,
            already_on => {
                self.power = already_on;
                return;
            }
        };
        // A fresh boot must not replay touches that arrived while the device was off.
        self.handles.touch.clear();
        let thread = spawn_device_thread(
            self.hardware.clone(),
            self.digest.clone(),
            self.identity.clone(),
            self.handles.clone(),
            flash,
        );
        self.power = Power::On(thread);
    }

    /// Power off: stop the thread (RAM gone), keep its flash here (NVS preserved), and
    /// darken the screen — clear the framebuffer and push one blank frame so the tray and
    /// `screen` show a dark, powered-off device rather than the last live frame. No-op if
    /// already off.
    fn power_off(&mut self) {
        let thread = match std::mem::replace(&mut self.power, Power::Off(RamFlash::new())) {
            Power::On(thread) => thread,
            already_off => {
                self.power = already_off;
                return;
            }
        };
        let flash = thread.power_off();
        self.handles.framebuffer.clear();
        let (w, h, rgba) = self.handles.framebuffer.export_rgba();
        (self.handles.on_frame)(w, h, rgba);
        self.power = Power::Off(flash);
    }

    /// Wipe the NVS to what the device's own erase leaves, and leave the slot powered off.
    ///
    /// Boots once on the blank flash first: the header, and the identity it carries, is
    /// only minted by a boot, and a slot left unplugged would otherwise keep reporting the
    /// identity of a device that no longer exists.
    fn erase(&mut self) {
        self.power_off();
        self.power = Power::Off(RamFlash::new());
        self.power_on();
        self.power_off();
    }
}

/// What sits on one side of a device's link in a given chain order. Comparing a device's
/// old vs new neighbor tells us whether that link physically changed and must be re-cabled.
#[derive(PartialEq)]
enum Neighbor {
    /// The coordinator USB port (only an upstream — the head device).
    Coord,
    /// The end of the chain (only a downstream — the tail device).
    End,
    /// An adjacent device by index.
    Device(usize),
    /// The device is not in the chain (powered off).
    Off,
}

struct RouterState {
    /// The coordinator endpoint (a clone of what `VirtualSerial::single` drives): the
    /// coordinator writes `coord.tx` and reads `coord.rx`, so the router drains `coord.tx`
    /// (coordinator output) and pushes `coord.rx` (toward the coordinator).
    coord: HostEnd,
    /// The coordinator port's presence; pulsed down only when the HEAD device changes, to
    /// re-enumerate the device now on the USB port.
    port: PortConnection,
    /// When to bring the port back up after a re-cable (`None` = up / no pending pulse).
    reconnect_at: Option<Instant>,
    /// One entry per device ever added; a removed device leaves a tombstone (`None`) so
    /// indices — and therefore device numbers — never shift or get reused.
    links: Vec<Option<DeviceLink>>,
    /// Device indices in chain order; `order[0]` is the head on the coordinator port.
    order: Vec<usize>,
}

impl RouterState {
    /// A device's upstream/downstream neighbors in `order` (`Off` if not in the chain).
    fn neighbors(order: &[usize], device: usize) -> (Neighbor, Neighbor) {
        match order.iter().position(|&d| d == device) {
            None => (Neighbor::Off, Neighbor::Off),
            Some(pos) => {
                let up = if pos == 0 {
                    Neighbor::Coord
                } else {
                    Neighbor::Device(order[pos - 1])
                };
                let down = if pos + 1 == order.len() {
                    Neighbor::End
                } else {
                    Neighbor::Device(order[pos + 1])
                };
                (up, down)
            }
        }
    }

    /// Re-cable from `previous` to the current `self.order`, disturbing ONLY what changed:
    /// refresh every device's downstream-detect, and clear a link's channels (dropping stale
    /// in-flight bytes so the firmware re-handshakes that hop) only when that device's
    /// neighbor on that side actually changed. A device whose upstream and downstream are
    /// unchanged is left completely alone — its session keeps running. The coordinator
    /// channels are cleared only when the head device changed (see [`ChainRouter::set_chain`]
    /// for the matching port pulse); an unchanged head keeps its coordinator session.
    fn recompute(&mut self, previous: &[usize]) {
        for (idx, link) in self.links.iter().enumerate() {
            let Some(link) = link else { continue };
            let (old_up, old_down) = Self::neighbors(previous, idx);
            let (new_up, new_down) = Self::neighbors(&self.order, idx);
            link.downstream_present
                .set_connected(matches!(new_down, Neighbor::Device(_)));
            if old_up != new_up {
                link.up.rx.clear();
                link.up.tx.clear();
            }
            if old_down != new_down {
                link.down.rx.clear();
                link.down.tx.clear();
            }
        }
        if previous.first() != self.order.first() {
            self.coord.rx.clear();
            self.coord.tx.clear();
        }
    }

    /// One forwarding tick over the current order. Each channel is handled exactly once
    /// (no double-drain that could discard a byte a device wrote between steps): spliced
    /// outputs are forwarded; un-spliced outputs (the tail's downstream, every off-chain
    /// device) are drained and discarded so they can't grow or leave stale bytes.
    fn forward_once(&self, buf: &mut Vec<u8>) {
        let drain_to = |from: &HostEnd, to_tx: &ByteChannel, buf: &mut Vec<u8>| {
            buf.clear();
            from.rx.drain(buf);
            if !buf.is_empty() {
                to_tx.push(buf);
            }
        };

        // coordinator <-> head
        match self.order.first() {
            Some(&head) => {
                buf.clear();
                self.coord.tx.drain(buf);
                if !buf.is_empty() {
                    self.link(head).up.tx.push(buf);
                }
                drain_to(&self.link(head).up, &self.coord.rx, buf);
            }
            None => {
                // No head: discard whatever the coordinator emits.
                buf.clear();
                self.coord.tx.drain(buf);
            }
        }

        // adjacent pairs: prev.downstream <-> next.upstream
        for pair in self.order.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            // a's downstream output -> b's upstream input
            buf.clear();
            self.link(a).down.rx.drain(buf);
            if !buf.is_empty() {
                self.link(b).up.tx.push(buf);
            }
            // b's upstream output -> a's downstream input
            buf.clear();
            self.link(b).up.rx.drain(buf);
            if !buf.is_empty() {
                self.link(a).down.tx.push(buf);
            }
        }

        // the tail has no child: discard its downstream output
        if let Some(&tail) = self.order.last() {
            buf.clear();
            self.link(tail).down.rx.drain(buf);
        }

        // off-chain devices: discard both outputs (their inputs are never fed -> powered off)
        for (idx, link) in self.links.iter().enumerate() {
            let Some(link) = link else { continue };
            if !self.order.contains(&idx) {
                buf.clear();
                link.up.rx.drain(buf);
                buf.clear();
                link.down.rx.drain(buf);
            }
        }
    }

    /// The link of a device in the CURRENT order — live by invariant (`set_chain`
    /// rejects removed indices and removal tombstones only after leaving the order).
    fn link(&self, index: usize) -> &DeviceLink {
        self.links[index]
            .as_ref()
            .expect("order contains only live devices")
    }
}

/// A slot-addressed failure. The router speaks slot INDICES — it has no notion of the
/// app pool's logical device numbers — so number-aware callers translate variants into
/// number-labeled messages instead of parsing strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotError {
    OutOfRange {
        index: usize,
        count: usize,
    },
    Removed {
        index: usize,
    },
    ListedTwice {
        index: usize,
    },
    Connected {
        index: usize,
    },
    IdentityInPool {
        id: DeviceId,
    },
    /// A live device already holds this device's DS key.
    DsKeyInPool,
    /// The fleet left this bench in one hand-off ([`ChainRouter::pocket_fleet`]), and the
    /// bench takes no more changes: nothing may happen here that the hand-off did not carry.
    HandedOff,
}

impl core::fmt::Display for SlotError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SlotError::OutOfRange { index, count } => {
                write!(f, "no device slot {index} (have {count})")
            }
            SlotError::Removed { index } => write!(f, "device slot {index} was removed"),
            SlotError::ListedTwice { index } => {
                write!(f, "device slot {index} listed more than once")
            }
            SlotError::Connected { index } => {
                write!(
                    f,
                    "device slot {index} is connected; unplug it before saving its state"
                )
            }
            SlotError::DsKeyInPool => {
                write!(f, "a device with the same DS key is already in the pool")
            }
            SlotError::IdentityInPool { id } => {
                write!(f, "a device with identity {id} is already in the pool")
            }
            SlotError::HandedOff => {
                write!(
                    f,
                    "the fleet has been handed off; it takes no more changes here"
                )
            }
        }
    }
}

impl std::error::Error for SlotError {}

/// What the `slots` mutex guards: the slots, and whether they have all been handed off. A
/// mutator has to read that under the same hold it changes the slots under, which keeping
/// both behind the one lock makes the only way to read it.
struct Slots {
    /// One slot per device ever added; a removed device leaves a `None` tombstone, so
    /// indices never shift or get reused.
    devices: Vec<Option<DeviceSlot>>,
    /// Set by [`ChainRouter::pocket_fleet`], after which every mutation errors.
    handed_off: bool,
}

impl Slots {
    fn ensure_not_handed_off(&self) -> Result<(), SlotError> {
        if self.handed_off {
            return Err(SlotError::HandedOff);
        }
        Ok(())
    }
}

impl core::ops::Deref for Slots {
    type Target = Vec<Option<DeviceSlot>>;

    fn deref(&self) -> &Self::Target {
        &self.devices
    }
}

impl core::ops::DerefMut for Slots {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.devices
    }
}

/// Owns the device power slots and the byte-forwarding thread. Dropping it stops the
/// forwarding thread and then drops the slots, which powers off (stops + joins) every
/// running device thread.
pub struct ChainRouter {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    state: Arc<Mutex<RouterState>>,
    /// One slot per device ever added (a removed device leaves a `None` tombstone, so
    /// indices never shift or get reused). Held by `set_chain` across the WHOLE mutation
    /// (so it serializes concurrent re-cables — see `set_chain`) and by the
    /// construction-time accessors. Never taken by the fast forwarding loop, so a slow
    /// thread join on power-off never stalls byte forwarding.
    slots: Mutex<Slots>,
    /// Test-only seam: a hook `set_chain` invokes at its publish point (still holding
    /// `slots`), letting a test simulate a preemption there and prove a concurrent caller
    /// cannot interleave.
    #[cfg(test)]
    publish_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl ChainRouter {
    /// Build the router from one [`SlotSpec`] per device and the initial chain `order`
    /// (device indices; `order[0]` is the head). Allocates each device's stable handles,
    /// boots every device once to learn its stable id, then powers off any device not in
    /// `order`. Pass a clone of the `HostEnd` and the `PortConnection` of the same
    /// `VirtualSerial::single` as `coord`/`port`.
    pub fn new(
        coord: HostEnd,
        port: PortConnection,
        specs: Vec<SlotSpec>,
        order: Vec<usize>,
    ) -> Self {
        let mut slots: Vec<Option<DeviceSlot>> = Vec::with_capacity(specs.len());
        let mut links: Vec<Option<DeviceLink>> = Vec::with_capacity(specs.len());
        for (nth, spec) in specs.into_iter().enumerate() {
            // Boot once to learn the (stable) device id; `order` below powers off any
            // device that shouldn't start connected.
            let (slot, link) = Self::build_slot(spec, nth);
            slots.push(Some(slot));
            links.push(Some(link));
        }

        // Devices not in the initial order start powered off (their flash is preserved).
        for (idx, slot) in slots.iter_mut().enumerate() {
            if !order.contains(&idx) {
                slot.as_mut().expect("just built").power_off();
            }
        }

        let mut initial = RouterState {
            coord,
            port,
            reconnect_at: None,
            links,
            order,
        };
        if initial.order.is_empty() {
            initial.port.set_connected(false);
        }
        // No previous chain at construction: every in-chain device is a fresh cable-up.
        initial.recompute(&[]);
        let state = Arc::new(Mutex::new(initial));

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let loop_state = state.clone();
        let join = thread::spawn(move || {
            let mut buf = Vec::new();
            while !thread_stop.load(Ordering::Relaxed) {
                {
                    let mut state = loop_state.lock().unwrap();
                    // Bring the port back up once the re-cable down-time has elapsed.
                    if let Some(at) = state.reconnect_at {
                        if Instant::now() >= at {
                            state.port.set_connected(true);
                            state.reconnect_at = None;
                        }
                    }
                    state.forward_once(&mut buf);
                }
                thread::sleep(TICK);
            }
        });

        Self {
            stop,
            join: Some(join),
            state,
            slots: Mutex::new(Slots {
                devices: slots,
                handed_off: false,
            }),
            #[cfg(test)]
            publish_hook: Mutex::new(None),
        }
    }

    /// Whether the fleet has been handed off: whether every mutation here now errors.
    pub fn is_handed_off(&self) -> bool {
        self.slots.lock().unwrap().handed_off
    }

    /// Build one device's power slot + its router-side link from a [`SlotSpec`]: allocate
    /// the stable peripherals (screen/touch) and the upstream/downstream pipe pair, then
    /// boot once to learn the (stable) device id. The device starts powered ON; the caller
    /// decides final power (the constructor powers off any device not in the initial order;
    /// [`add_device`](Self::add_device) powers a newly-added device off until it's connected).
    fn build_slot(spec: SlotSpec, nth: usize) -> (DeviceSlot, DeviceLink) {
        Self::build_slot_from(
            SimHardware::provision(spec.seed, nth, spec.factory),
            spec.digest,
            spec.on_frame,
            RamFlash::new(),
        )
    }

    /// [`build_slot`](Self::build_slot), booting from the given flash instead of a fresh
    /// one — the restore-from-saved-state construction (the flash carries the header, so
    /// the restored device has the same identity, shares intact).
    fn build_slot_from(
        hardware: SimHardware,
        digest: Sha256Digest,
        on_frame: FrameSink,
        flash: RamFlash,
    ) -> (DeviceSlot, DeviceLink) {
        let (up_io, up_host) = pipe();
        let (down_io, down_host) = pipe();
        let downstream_present = LinkGate::new(false);
        let handles = DeviceHandles {
            upstream_io: up_io,
            downstream_io: down_io,
            framebuffer: SharedFramebuffer::new(),
            touch: TouchQueue::new(),
            observation: SimObservation::new(),
            downstream_present: Some(downstream_present.clone()),
            on_frame,
        };
        let digest = FirmwareDigestCell::new(digest);
        let identity = DeviceIdentityCell::new();
        let thread = spawn_device_thread(
            hardware.clone(),
            digest.clone(),
            identity.clone(),
            handles.clone(),
            flash,
        );
        let slot = DeviceSlot {
            hardware,
            digest,
            handles,
            identity,
            power: Power::On(thread),
        };
        let link = DeviceLink {
            up: up_host,
            down: down_host,
            downstream_present,
        };
        (slot, link)
    }

    /// Append a new device to the fleet at runtime and return its index (the new highest
    /// index — the fleet only ever grows, so indices stay contiguous). The device starts
    /// DISCONNECTED (powered off, not in the chain); plug it in with
    /// [`connect`](Self::connect). The slot+link are built OUTSIDE the locks (the boot-for-id
    /// is slow), then pushed while holding `slots` THEN `state` — the same lock order as
    /// [`set_chain`](Self::set_chain), so a concurrent re-cable serializes here and the
    /// `slots.len() == links.len()` invariant the forwarding loop relies on stays atomic. The
    /// forwarding loop drains the new (off-chain) device's channels until it is connected.
    pub fn add_device(&self, spec: SlotSpec) -> Result<usize, SlotError> {
        // Not held across the slow provisioning and boot, so concurrent adds can share a case
        // colour; colour only tells devices apart at a glance.
        let nth = self.slots.lock().unwrap().len();
        let (slot, link) = Self::build_slot(spec, nth);
        self.insert_slot(slot, link)
    }

    /// The ONE insertion boundary, shared by fresh adds and saved-state restores: power
    /// the built slot off, then — under the locks — enforce one-device-per-identity and
    /// publish at a fresh index. The check matters for RESTORES: the same saved state
    /// carries the same flash header, so restoring it twice would put one device in the
    /// pool twice — a duplicate in every coordinator map keyed by identity. (A fresh add
    /// mints its identity from a per-boot RNG, so it cannot collide by construction.)
    fn insert_slot(&self, mut slot: DeviceSlot, link: DeviceLink) -> Result<usize, SlotError> {
        slot.power_off();
        let mut slots = self.slots.lock().unwrap();
        slots.ensure_not_handed_off()?;
        Self::admit(slots.iter().flatten(), &slot)?;
        let mut state = self.state.lock().unwrap();
        let index = slots.len();
        slots.push(Some(slot));
        state.links.push(Some(link));
        Ok(index)
    }

    /// One device per identity and per DS key: whether `slot` may join `present`. Identity
    /// is checked against all of them first, so a copy of a device that is still here is
    /// refused as that device, and only otherwise as the same hardware.
    fn admit<'a>(
        mut present: impl Iterator<Item = &'a DeviceSlot> + Clone,
        slot: &DeviceSlot,
    ) -> Result<(), SlotError> {
        let new_id = slot.live_identity();
        if present
            .clone()
            .any(|existing| existing.live_identity() == new_id)
        {
            return Err(SlotError::IdentityInPool { id: new_id });
        }
        if present.any(|existing| existing.hardware.same_ds_key(&slot.hardware)) {
            return Err(SlotError::DsKeyInPool);
        }
        Ok(())
    }

    /// Re-cable the chain to `order` (device indices in chain order). Diffs membership
    /// against the current chain and applies POWER accordingly: a device removed from the
    /// order is powered off (thread stopped, flash kept, screen darkened); a device added
    /// is powered on (a fresh loop boots from the preserved flash); a device that stays
    /// (pure reorder) keeps its thread running. Then re-derives the splices +
    /// downstream-detect flags and pulses the coordinator port down so the bus fully
    /// re-enumerates over the new topology. The port comes back up after [`RECABLE_DOWN`].
    ///
    /// Validates at this shared boundary (all callers go through here): every index must
    /// be `< device_count` and appear at most once. An invalid `order` is rejected with
    /// `Err` and the chain — and all device power — is left untouched.
    pub fn set_chain(&self, order: Vec<usize>) -> Result<(), SlotError> {
        let mut slots = self.slots.lock().unwrap();
        self.apply_order_locked(&mut slots, order)
    }

    /// The ONE locked chain mutation, shared by every mutator (`set_chain`, `connect`,
    /// `disconnect`, `remove_device`): validate, diff power, publish. The caller passes
    /// its `slots` guard — held across the WHOLE mutation, so the diff baseline and the
    /// published order are one atomic step AND a caller can compose further steps
    /// (removal's tombstone) into the same transaction. Two concurrent mutators
    /// serialize on `slots`; the fast forwarding loop never takes it (it reads
    /// `state`), so holding it across the thread joins below does not stall byte
    /// forwarding.
    fn apply_order_locked(&self, slots: &mut Slots, order: Vec<usize>) -> Result<(), SlotError> {
        slots.ensure_not_handed_off()?;
        let count = slots.len();
        let mut seen = vec![false; count];
        for &index in &order {
            if index >= count {
                return Err(SlotError::OutOfRange { index, count });
            }
            if slots[index].is_none() {
                return Err(SlotError::Removed { index });
            }
            if std::mem::replace(&mut seen[index], true) {
                return Err(SlotError::ListedTwice { index });
            }
        }

        // Diff membership: removed -> power off, added -> power on. (A device present in
        // both orders is a pure reorder — leave its thread running.)
        let current = self.state.lock().unwrap().order.clone();
        for &index in &current {
            if !order.contains(&index) {
                slots[index].as_mut().expect("was in the order").power_off();
            }
        }
        for &index in &order {
            if !current.contains(&index) {
                slots[index].as_mut().expect("validated live").power_on();
            }
        }

        // Test seam: simulate a preemption at the publish point — still holding `slots` —
        // so a test can assert a concurrent caller cannot interleave here.
        #[cfg(test)]
        {
            let hook = self.publish_hook.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook();
            }
        }

        // Pulse the coordinator port ONLY if the head changed: the USB port is bound to the
        // head's upstream, so a head swap must re-enumerate, but an unchanged head keeps its
        // coordinator session. Downstream add/remove is handled by the firmware's
        // downstream-detect (recompute refreshes it), so untouched devices never restart.
        // The port models the head's CABLE, so with no head there is no port: an emptied
        // chain stays down (no reconnect scheduled — also cancelling any pending pulse)
        // until a head returns. Bringing it back up on a timer with nothing behind it would
        // hand the coordinator a live-looking port whose reads can only ever time out.
        let head_changed = order.first() != current.first();
        let mut state = self.state.lock().unwrap();
        state.order = order;
        state.recompute(&current);
        if head_changed {
            state.port.set_connected(false);
            state.reconnect_at = state.order.first().map(|_| Instant::now() + RECABLE_DOWN);
        }
        Ok(())
    }

    /// The current chain order (device indices; `[0]` is the head). These are exactly the
    /// powered-on devices, in chain order.
    pub fn chain(&self) -> Vec<usize> {
        self.state.lock().unwrap().order.clone()
    }

    /// Ensure `index` names a live slot, or return the tombstone/range error.
    fn ensure_live(slots: &[Option<DeviceSlot>], index: usize) -> Result<(), SlotError> {
        match slots.get(index) {
            Some(Some(_)) => Ok(()),
            Some(None) => Err(SlotError::Removed { index }),
            None => Err(SlotError::OutOfRange {
                index,
                count: slots.len(),
            }),
        }
    }

    /// Connect `device` by plugging it into the TAIL of the daisy chain (a new device joins
    /// at the end). Idempotent when already connected; errs on a removed/unknown device.
    /// The single source of truth for "connect a device", used by every surface (FRB
    /// `SimDevice`, the device socket, the tray). Reads the current order under the same
    /// `slots` hold as the mutation, so two concurrent connects cannot both append.
    pub fn connect(&self, device: usize) -> Result<(), SlotError> {
        let mut slots = self.slots.lock().unwrap();
        Self::ensure_live(&slots, device)?;
        let mut order = self.state.lock().unwrap().order.clone();
        if order.contains(&device) {
            return Ok(());
        }
        order.push(device);
        self.apply_order_locked(&mut slots, order)
    }

    /// Disconnect `device` AND everything downstream of it — pulling a device out of a daisy
    /// chain cuts power and comms to every device below it (they were reached, and powered,
    /// through it). Idempotent when not connected; errs on a removed/unknown device. The
    /// single source of truth for "disconnect a device", used by every surface.
    pub fn disconnect(&self, device: usize) -> Result<(), SlotError> {
        let mut slots = self.slots.lock().unwrap();
        Self::ensure_live(&slots, device)?;
        let order = self.state.lock().unwrap().order.clone();
        match order.iter().position(|&d| d == device) {
            None => Ok(()),
            Some(pos) => self.apply_order_locked(&mut slots, order[..pos].to_vec()),
        }
    }

    /// Remove device `index` from the fleet: disconnect it (daisy-chain semantics —
    /// everything downstream falls off with it) and free its slot. The index becomes a
    /// TOMBSTONE — never reused, so surviving devices keep their numbers — and every
    /// later operation on it errors. The freed slot's thread is joined (power-off) and
    /// its flash dropped: removal is the device leaving the bench, not going in a
    /// drawer — save its state first if it matters.
    ///
    /// One `slots`-held transaction end to end: the un-cable and the tombstone cannot
    /// interleave with a concurrent connect/re-cable, which would otherwise republish
    /// the device between them and leave the forwarding loop dereferencing a dead link.
    pub fn remove_device(&self, index: usize) -> Result<(), SlotError> {
        let mut slots = self.slots.lock().unwrap();
        Self::ensure_live(&slots, index)?;
        let order = self.state.lock().unwrap().order.clone();
        if let Some(pos) = order.iter().position(|&d| d == index) {
            self.apply_order_locked(&mut slots, order[..pos].to_vec())?;
        }
        slots[index] = None;
        self.state.lock().unwrap().links[index] = None;
        Ok(())
    }

    /// Erase every device in place, as if each were wiped on the bench: the same hardware
    /// (eFuse keys, factory data) and firmware digest on a blank NVS, so each re-enumerates
    /// under a NEW id. Indices and the chain order are unchanged; every connected device
    /// power-cycles.
    ///
    /// One `slots`-held transaction, so no concurrent mutator sees a half-erased fleet.
    pub fn erase_all(&self) -> Result<(), SlotError> {
        let mut slots = self.slots.lock().unwrap();
        let order = self.state.lock().unwrap().order.clone();
        self.apply_order_locked(&mut slots, Vec::new())?;
        for slot in slots.iter_mut().flatten() {
            slot.erase();
        }
        self.apply_order_locked(&mut slots, order)
    }

    /// Hand the whole fleet off in one step: every device is unplugged and leaves the bench,
    /// and the bench takes no more changes. Returns each device's durable state by index,
    /// and the chain they were in.
    ///
    /// One `slots`-held transaction, and terminal. A mutation racing it either landed first
    /// and is in what this returns, or finds the fleet gone and is refused. None can be
    /// acknowledged and then left behind — which is what a snapshot taken a device at a
    /// time, with the bench still open, would allow.
    pub fn pocket_fleet(&self) -> Result<PocketedFleet, SlotError> {
        let mut slots = self.slots.lock().unwrap();
        let chain = self.state.lock().unwrap().order.clone();
        self.apply_order_locked(&mut slots, Vec::new())?;
        slots.handed_off = true;
        let mut state = self.state.lock().unwrap();
        let mut devices = Vec::new();
        for (index, slot) in slots.iter_mut().enumerate() {
            let Some(DeviceSlot {
                hardware,
                digest,
                power,
                ..
            }) = slot.take()
            else {
                continue;
            };
            state.links[index] = None;
            let Power::Off(flash) = power else {
                unreachable!("an un-cabled device is powered off (membership IS power)");
            };
            devices.push((
                index,
                crate::DeviceSavedState {
                    hardware,
                    digest: digest.get(),
                    flash,
                },
            ));
        }
        Ok(PocketedFleet { devices, chain })
    }

    /// Bring a pocketed fleet onto this bench in one step: every device arrives unplugged,
    /// then the ones in `chain` (positions into `devices`, head first) are plugged in
    /// BEHIND whatever is already chained here. Returns the new indices, in `devices` order.
    ///
    /// The boots run outside the locks, like [`add_device`](Self::add_device). Admission,
    /// the inserts and the re-cable are then one `slots`-held publish: nothing can meet
    /// part of the fleet, or see an arriving device plugged in before its turn. All of it
    /// arrives or none does.
    pub fn restore_fleet(
        &self,
        devices: Vec<(crate::DeviceSavedState, FrameSink)>,
        chain: Vec<usize>,
    ) -> Result<Vec<usize>, SlotError> {
        let count = devices.len();
        let mut chained = vec![false; count];
        for &position in &chain {
            if position >= count {
                return Err(SlotError::OutOfRange {
                    index: position,
                    count,
                });
            }
            if std::mem::replace(&mut chained[position], true) {
                return Err(SlotError::ListedTwice { index: position });
            }
        }
        let arriving: Vec<(DeviceSlot, DeviceLink)> = devices
            .into_iter()
            .map(|(saved, on_frame)| {
                let (mut slot, link) =
                    Self::build_slot_from(saved.hardware, saved.digest, on_frame, saved.flash);
                slot.power_off();
                (slot, link)
            })
            .collect();

        let mut slots = self.slots.lock().unwrap();
        slots.ensure_not_handed_off()?;
        for (nth, (slot, _)) in arriving.iter().enumerate() {
            let earlier = arriving[..nth].iter().map(|(slot, _)| slot);
            Self::admit(slots.iter().flatten().chain(earlier), slot)?;
        }
        let first = slots.len();
        let mut order = {
            let mut state = self.state.lock().unwrap();
            for (slot, link) in arriving {
                slots.push(Some(slot));
                state.links.push(Some(link));
            }
            state.order.clone()
        };
        order.extend(chain.into_iter().map(|position| first + position));
        self.apply_order_locked(&mut slots, order).expect(
            "the chain already held plus arrivals just inserted, each listed once, is a valid order",
        );
        Ok((first..first + count).collect())
    }

    /// The durable state of device `index` — hardware, announced digest, flash. Requires the
    /// device DISCONNECTED: a running slot's flash lives in its thread ("unplug it, then
    /// pocket it" is the physical action anyway), and membership IS power, so a
    /// disconnected device's flash is parked in the slot. Atomic: liveness, membership,
    /// and the flash clone happen under one slots-then-state hold.
    pub fn save_device_state(&self, index: usize) -> Result<crate::DeviceSavedState, SlotError> {
        let slots = self.slots.lock().unwrap();
        Self::ensure_live(&slots, index)?;
        if self.state.lock().unwrap().order.contains(&index) {
            return Err(SlotError::Connected { index });
        }
        let slot = slots[index].as_ref().expect("just checked");
        let Power::Off(flash) = &slot.power else {
            unreachable!("a disconnected device is powered off (membership IS power)");
        };
        Ok(crate::DeviceSavedState {
            hardware: slot.hardware.clone(),
            digest: slot.digest.get(),
            flash: flash.clone(),
        })
    }

    /// Restore a device from a [`DeviceSavedState`](crate::DeviceSavedState) as a NEW fleet
    /// member (fresh index — numbers are never reused) and return its index. Same seed +
    /// same flash ⇒ the SAME device identity, so this REJECTS a saved state whose identity
    /// is already live in the pool: the physical model has one device per identity, and a
    /// duplicate would collide in every coordinator map keyed by it. The boot-for-id runs
    /// outside the locks (it is slow), like [`add_device`](Self::add_device); the
    /// duplicate check and the push are one locked step, and a losing racer is rejected.
    pub fn add_device_from_saved_state(
        &self,
        saved: crate::DeviceSavedState,
        on_frame: FrameSink,
    ) -> Result<usize, SlotError> {
        let (slot, link) =
            Self::build_slot_from(saved.hardware, saved.digest, on_frame, saved.flash);
        self.insert_slot(slot, link)
    }

    /// Whether device `index` is a live (non-removed) member of the fleet.
    pub fn is_live(&self, index: usize) -> bool {
        matches!(self.slots.lock().unwrap().get(index), Some(Some(_)))
    }

    /// Whether device `index` is currently in the chain — a STATE read, so a removed
    /// device is the tombstone error, not `false` (which would claim "exists,
    /// disconnected"). Liveness and membership are read under the same slots-then-state
    /// hold every mutation uses, so the answer can't straddle a concurrent removal.
    pub fn is_connected(&self, index: usize) -> Result<bool, SlotError> {
        let slots = self.slots.lock().unwrap();
        Self::ensure_live(&slots, index)?;
        Ok(self.state.lock().unwrap().order.contains(&index))
    }

    /// Device `index`'s CURRENT id. Stable across power-cycles and saved-state restores
    /// (both carry the flash header it derives from) and NEW after an erase, which
    /// re-inits that header — so callers must read it live rather than cache it.
    pub fn device_id(&self, index: usize) -> Result<DeviceId, SlotError> {
        self.with_live_slot(index, |slot| slot.live_identity())
    }

    /// Set device `index`'s firmware digest — powered or not; the next announce
    /// (a replug's re-handshake, or the next boot) reports it. See
    /// [`FirmwareDigestCell`] for the writer semantics.
    pub fn set_firmware_digest(&self, index: usize, digest: Sha256Digest) -> Result<(), SlotError> {
        let slots = self.slots.lock().unwrap();
        Self::ensure_live(&slots, index)?;
        slots[index]
            .as_ref()
            .expect("just checked")
            .digest
            .set(digest);
        Ok(())
    }

    /// Read a LIVE slot, atomically: liveness check and resource read happen under one
    /// `slots` hold, so a concurrent removal can only land before (clear error) or after
    /// (the cloned `Arc`-backed resource stays safely inert) — never between as a panic.
    fn with_live_slot<T>(
        &self,
        index: usize,
        read: impl FnOnce(&DeviceSlot) -> T,
    ) -> Result<T, SlotError> {
        let slots = self.slots.lock().unwrap();
        Self::ensure_live(&slots, index)?;
        Ok(read(slots[index].as_ref().expect("just checked")))
    }

    /// A clone of device `index`'s STABLE framebuffer handle — the same screen surface
    /// every power-on draws into, so a handle captured once keeps showing the live (or
    /// darkened-off) device across reboots.
    pub fn framebuffer(&self, index: usize) -> Result<SharedFramebuffer, SlotError> {
        self.with_live_slot(index, |slot| slot.handles.framebuffer.clone())
    }

    /// A clone of device `index`'s STABLE touch queue — every power-on reads from it, so a
    /// handle captured once keeps driving whatever thread is currently powered.
    pub fn touch(&self, index: usize) -> Result<TouchQueue, SlotError> {
        self.with_live_slot(index, |slot| slot.handles.touch.clone())
    }

    /// A clone of device `index`'s STABLE screen observation — every power-on publishes
    /// into it (and clears it on power-off), so a handle captured once keeps observing
    /// whatever thread is currently powered.
    pub fn observation(&self, index: usize) -> Result<SimObservation, SlotError> {
        self.with_live_slot(index, |slot| slot.handles.observation.clone())
    }

    /// Whether device `index` currently has a running thread (powered on). The sim-13
    /// invariant is that this equals `chain().contains(&index)`.
    #[cfg(test)]
    fn is_powered(&self, index: usize) -> bool {
        matches!(
            self.slots.lock().unwrap()[index],
            Some(DeviceSlot {
                power: Power::On(_),
                ..
            })
        )
    }

    /// Install the publish-point hook (see [`ChainRouter::publish_hook`]).
    #[cfg(test)]
    fn set_publish_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.publish_hook.lock().unwrap() = Some(hook);
    }
}

impl Drop for ChainRouter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        // `slots` drops next: each powered-on slot joins its device thread.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmware::SimFirmware;
    use crate::input::DeviceInput;
    use crate::{Point, TouchEvent, TouchGesture, VirtualSerial};
    use frostsnap_comms::{CoordinatorSendBody, CoordinatorSendMessage};
    use frostsnap_coordinator::{DeviceChange, UsbSerialManager};
    use frostsnap_core::DeviceId;
    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn host() -> HostEnd {
        HostEnd {
            rx: ByteChannel::new(),
            tx: ByteChannel::new(),
        }
    }

    /// Whether the framebuffer is entirely black — the powered-off look. A booted device
    /// renders non-black UI content, so this distinguishes off (dark) from on (rendered).
    fn is_dark(fb: &SharedFramebuffer) -> bool {
        let (_, _, rgba) = fb.export_rgba();
        rgba.chunks(4)
            .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
    }

    /// Block until `cond` holds or the deadline passes; returns whether it held.
    fn wait_until(cond: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cond()
    }

    fn specs(count: u64, base_seed: u64) -> Vec<SlotSpec> {
        (0..count)
            .map(|i| SlotSpec {
                seed: base_seed + i,
                factory: SimFactory::Genuine,
                digest: SimFirmware::PLACEHOLDER_DIGEST,
                on_frame: Arc::new(|_, _, _| {}),
            })
            .collect()
    }

    // The router presents a runtime-reconfigurable chain over ONE coordinator port, and
    // chain membership IS power: [0,1,2] registers all three via relay; set_chain([1])
    // POWERS OFF 0 and 2 (their threads stop) leaving ONLY device index 1 (proving a device
    // connects independently / becomes the head); and restoring the chain POWERS THEM BACK
    // ON (a fresh boot from preserved flash) so they re-register with their STABLE ids.
    #[test]
    fn router_chain_registers_then_reconfigures_over_one_port() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();

        let router = ChainRouter::new(coord, port, specs(3, 10), vec![0, 1, 2]);
        let ids: Vec<DeviceId> = (0..3).map(|i| router.device_id(i).unwrap()).collect();
        assert_eq!(
            ids.iter().collect::<HashSet<_>>().len(),
            3,
            "distinct device ids"
        );

        let mut manager = UsbSerialManager::new(Box::new(serial));

        // Pump the manager (naming devices as asked) into `live` until `pred` holds.
        let mut live: HashSet<DeviceId> = HashSet::new();
        let pump = |manager: &mut UsbSerialManager,
                    live: &mut HashSet<DeviceId>,
                    pred: &dyn Fn(&HashSet<DeviceId>) -> bool|
         -> bool {
            let deadline = Instant::now() + Duration::from_secs(90);
            while Instant::now() < deadline {
                for change in manager.poll_ports() {
                    match change {
                        DeviceChange::NeedsName { id } => {
                            manager.accept_device_name(id, "Sim".to_string());
                        }
                        DeviceChange::Registered { id, .. } => {
                            live.insert(id);
                        }
                        DeviceChange::Disconnected { id } => {
                            live.remove(&id);
                        }
                        _ => {}
                    }
                }
                if pred(live) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        };

        let all: HashSet<DeviceId> = ids.iter().copied().collect();
        assert!(
            pump(&mut manager, &mut live, &|s| *s == all),
            "all three chained devices register over one port; saw {live:?}"
        );

        // Re-cable to just device index 1: 0 and 2 power off; only 1 stays (independent
        // connect / head).
        router.set_chain(vec![1]).unwrap();
        assert!(
            pump(&mut manager, &mut live, &|s| s.len() == 1
                && s.contains(&ids[1])),
            "set_chain([1]) leaves only device index 1; saw {live:?}"
        );

        // Re-cable to a REORDERED two-device chain (head=2 -> 0): 2 and 0 power back on
        // from preserved flash and register with their STABLE ids over an adjacency that
        // never existed in the original order.
        router.set_chain(vec![2, 0]).unwrap();
        assert!(
            pump(&mut manager, &mut live, &|s| s.len() == 2
                && s.contains(&ids[2])
                && s.contains(&ids[0])),
            "set_chain([2,0]) registers exactly devices 2 and 0; saw {live:?}"
        );

        // Re-cable to a REORDERED full chain (2 -> 0 -> 1): device 1 powers back on and
        // all three re-register over the reordered adjacencies (2->0 and 0->1).
        router.set_chain(vec![2, 0, 1]).unwrap();
        assert!(
            pump(&mut manager, &mut live, &|s| *s == all),
            "set_chain([2,0,1]) re-registers all three over the reordered chain; saw {live:?}"
        );
    }

    // Runtime growth (runtime-add-devices): add_device appends a device to a LIVE fleet
    // without disturbing the running chain. The new device starts off-chain (powered off,
    // not enumerated) with a fresh distinct id; connecting it plugs it into the TAIL, where
    // it boots and registers over the existing chain while the head and the other devices
    // keep their sessions — exactly the hot-plug a real daisy chain does.
    #[test]
    fn add_device_grows_fleet_and_connects_at_tail() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();

        let router = ChainRouter::new(coord, port, specs(2, 60), vec![0, 1]);
        let mut ids: Vec<DeviceId> = (0..2).map(|i| router.device_id(i).unwrap()).collect();

        let mut manager = UsbSerialManager::new(Box::new(serial));
        let mut live: HashSet<DeviceId> = HashSet::new();
        let pump = |manager: &mut UsbSerialManager,
                    live: &mut HashSet<DeviceId>,
                    pred: &dyn Fn(&HashSet<DeviceId>) -> bool|
         -> bool {
            let deadline = Instant::now() + Duration::from_secs(90);
            while Instant::now() < deadline {
                for change in manager.poll_ports() {
                    match change {
                        DeviceChange::NeedsName { id } => {
                            manager.accept_device_name(id, "Sim".to_string());
                        }
                        DeviceChange::Registered { id, .. } => {
                            live.insert(id);
                        }
                        DeviceChange::Disconnected { id } => {
                            live.remove(&id);
                        }
                        _ => {}
                    }
                }
                if pred(live) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        };

        // The initial two-device chain registers.
        let first_two: HashSet<DeviceId> = ids.iter().copied().collect();
        assert!(
            pump(&mut manager, &mut live, &|s| *s == first_two),
            "initial chain registers; saw {live:?}"
        );

        // Grow the fleet: a third device appears off-chain (powered off, not enumerated)
        // with a fresh distinct id, at the next contiguous index. The chain is untouched.
        let new_index = router
            .add_device(SlotSpec {
                seed: 99,
                factory: SimFactory::Genuine,
                digest: SimFirmware::PLACEHOLDER_DIGEST,
                on_frame: Arc::new(|_, _, _| {}),
            })
            .unwrap();
        assert_eq!(new_index, 2, "appended at the next contiguous index");
        let new_id = router.device_id(new_index).unwrap();
        assert!(!ids.contains(&new_id), "added device has a distinct id");
        assert_eq!(
            router.chain(),
            vec![0, 1],
            "add does not connect the device"
        );
        assert!(
            !router.is_powered(new_index),
            "added device starts powered off"
        );

        // Plug it into the tail: it powers on and registers over the existing chain while
        // devices 0 and 1 keep their sessions (head unchanged -> no port re-enumeration).
        router.connect(new_index).unwrap();
        ids.push(new_id);
        let all: HashSet<DeviceId> = ids.iter().copied().collect();
        assert_eq!(router.chain(), vec![0, 1, 2], "connected at the tail");
        assert!(
            router.is_powered(new_index),
            "connected device is powered on"
        );
        assert!(
            pump(&mut manager, &mut live, &|s| *s == all),
            "the added device registers at the tail without dropping the others; saw {live:?}"
        );
    }

    // set_chain validates at the boundary: an out-of-range or duplicate order is rejected
    // and leaves the current chain (and all device power) untouched.
    #[test]
    fn set_chain_rejects_invalid_orders() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port, specs(3, 20), vec![0, 1, 2]);

        assert!(router.set_chain(vec![0, 3]).is_err(), "index out of range");
        assert!(router.set_chain(vec![0, 0]).is_err(), "duplicate index");
        // Rejected attempts left the chain unchanged.
        assert_eq!(router.chain(), vec![0, 1, 2]);
        // A valid subset/reorder still applies.
        assert!(router.set_chain(vec![2, 0]).is_ok());
        assert_eq!(router.chain(), vec![2, 0]);
    }

    // Concurrent set_chain callers (FRB and device sockets run on different threads) must
    // never leave the published chain order disagreeing with which slots are powered — chain
    // membership IS power. The natural race window (between releasing the slots lock and
    // publishing the order, in a non-atomic implementation) is sub-microsecond, so we force
    // the dangerous interleaving deterministically: when the connect-all caller reaches the
    // publish point it signals, then pauses; the test releases the conflicting disconnect-all
    // caller into that pause. With set_chain atomic (slots held across the publish),
    // disconnect-all is blocked until connect-all finishes, so order and power agree. Without
    // it, disconnect-all powers everything off while connect-all is paused, then connect-all
    // publishes [0,1,2] last — leaving order=[0,1,2] with every slot off.
    #[test]
    fn concurrent_set_chain_keeps_membership_and_power_consistent() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = Arc::new(ChainRouter::new(coord, port, specs(3, 40), vec![0, 1, 2]));

        // Only the connect-all caller parks at the publish point (the baseline above and the
        // disconnect-all caller run on differently-named threads, so the hook ignores them).
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        router.set_publish_hook(Arc::new(move || {
            if std::thread::current().name() == Some("connect-all") {
                let _ = tx.lock().unwrap().send(());
                std::thread::sleep(Duration::from_millis(80));
            }
        }));

        let connect = std::thread::Builder::new()
            .name("connect-all".into())
            .spawn({
                let router = router.clone();
                move || router.set_chain(vec![0, 1, 2]).unwrap()
            })
            .unwrap();

        // Wait until connect-all is parked at its publish point, then race disconnect-all in.
        rx.recv().unwrap();
        let disconnect = std::thread::Builder::new()
            .name("disconnect-all".into())
            .spawn({
                let router = router.clone();
                move || router.set_chain(vec![]).unwrap()
            })
            .unwrap();

        connect.join().unwrap();
        disconnect.join().unwrap();

        // Whichever order won the race, power must match it exactly.
        let chain = router.chain();
        for index in 0..3 {
            assert_eq!(
                chain.contains(&index),
                router.is_powered(index),
                "device {index}: chain membership must equal power (chain={chain:?})"
            );
        }
    }

    // sim-13 acceptance: a disconnect powers the device off (screen dark, no new frames) and
    // a reconnect powers it back on, driven entirely through the handles captured ONCE up
    // front — the same `framebuffer`/`touch` clones `load_sim` hands to `SimDevice`. This proves
    // those long-lived handles keep driving the device across a
    // power-cycle (no orphaning onto a dead thread): frames return on reconnect and a touch
    // pushed through the pre-existing queue reaches the freshly-booted thread.
    #[test]
    fn disconnect_powers_off_and_reconnect_drives_through_the_same_handle() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();

        // A frame sink that counts frames, like the tray's StreamSink.
        let frames = Arc::new(AtomicUsize::new(0));
        let on_frame: FrameSink = {
            let frames = frames.clone();
            Arc::new(move |_, _, _| {
                frames.fetch_add(1, Ordering::SeqCst);
            })
        };
        let spec = SlotSpec {
            seed: 50,
            factory: SimFactory::Genuine,
            digest: SimFirmware::PLACEHOLDER_DIGEST,
            on_frame,
        };
        let router = ChainRouter::new(coord, port, vec![spec], vec![0]);

        // Capture the handles ONCE — exactly what SimDevice holds for the
        // device's whole life. Everything below drives the device through these, never
        // re-fetching after a power-cycle.
        let framebuffer = router.framebuffer(0).unwrap();
        let touch = router.touch(0).unwrap();
        let device_id = router.device_id(0).unwrap();

        // Boots and renders into the captured framebuffer.
        assert!(
            wait_until(|| !is_dark(&framebuffer)),
            "the device should render a boot frame"
        );

        // Disconnect = power off: the captured screen goes dark and no new frames arrive.
        router.set_chain(vec![]).unwrap();
        assert!(
            is_dark(&framebuffer),
            "a powered-off device's screen is dark through the same handle"
        );
        let frames_when_off = frames.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            frames.load(Ordering::SeqCst),
            frames_when_off,
            "a powered-off device pushes no new frames"
        );

        // Reconnect = power on (boot from preserved flash): the SAME handle sees a fresh
        // boot frame.
        router.set_chain(vec![0]).unwrap();
        assert!(
            wait_until(|| !is_dark(&framebuffer)),
            "reconnect re-boots the device — the screen returns through the same handle"
        );
        assert!(
            frames.load(Ordering::SeqCst) > frames_when_off,
            "new frames flow after reconnect"
        );

        // Touch through the PRE-EXISTING queue reaches the rebooted thread, which drains it.
        touch.push(TouchEvent {
            point: Point::new(120, 150),
            lift_up: false,
            gesture: TouchGesture::None,
        });
        assert!(
            wait_until(|| touch.pending() == 0),
            "the rebooted thread consumes touch pushed through the same handle"
        );

        // The id is stable across the whole power-cycle.
        assert_eq!(
            router.device_id(0).unwrap(),
            device_id,
            "the device id is stable across the power-cycle"
        );
    }

    // Regression: disconnecting the tail device must power off ONLY the tail — the head and
    // middle keep running and stay registered with the coordinator. (Before the surgical
    // re-cable, every set_chain pulsed the whole USB port, so disconnecting the back device
    // dropped the front device too — the coordinator re-enumerated everything.)
    #[test]
    fn disconnecting_the_tail_leaves_the_rest_connected() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port, specs(3, 60), vec![0, 1, 2]);
        let ids: Vec<DeviceId> = (0..3).map(|i| router.device_id(i).unwrap()).collect();
        let mut manager = UsbSerialManager::new(Box::new(serial));

        // Bring all three up.
        let mut live: HashSet<DeviceId> = HashSet::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline && live.len() < 3 {
            for change in manager.poll_ports() {
                match change {
                    DeviceChange::NeedsName { id } => {
                        manager.accept_device_name(id, "Sim".to_string());
                    }
                    DeviceChange::Registered { id, .. } => {
                        live.insert(id);
                    }
                    DeviceChange::Disconnected { id } => {
                        live.remove(&id);
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(live.len(), 3, "all three register first; saw {live:?}");

        // Disconnect the tail. The head and middle must NEVER be seen disconnecting; only
        // the tail leaves.
        router.set_chain(vec![0, 1]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut tail_gone = false;
        while Instant::now() < deadline && !tail_gone {
            for change in manager.poll_ports() {
                match change {
                    DeviceChange::NeedsName { id } => {
                        manager.accept_device_name(id, "Sim".to_string());
                    }
                    DeviceChange::Disconnected { id } => {
                        assert_ne!(
                            id, ids[0],
                            "the head must not drop when the tail is removed"
                        );
                        assert_ne!(
                            id, ids[1],
                            "the middle must not drop when the tail is removed"
                        );
                        if id == ids[2] {
                            tail_gone = true;
                        }
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            tail_gone,
            "the coordinator should see the tail device disconnect"
        );
    }

    // Removal tombstones: removing a device frees its slot but never its INDEX, so the
    // surviving devices keep their numbers, a later add gets a fresh index, and every
    // operation on the removed index is a clean error — the chain staying coherent
    // throughout (the removed device's downstream falls off with it, daisy-chain style).
    #[test]
    fn remove_device_tombstones_the_index_and_keeps_numbering_stable() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port, specs(3, 200), vec![0, 1, 2]);
        let ids: Vec<DeviceId> = (0..3).map(|i| router.device_id(i).unwrap()).collect();

        // Remove the MIDDLE device: it and its downstream leave the chain; the head keeps
        // its index and id; the tail (cut off by daisy-chain semantics) is re-connectable.
        router.remove_device(1).unwrap();
        assert_eq!(router.chain(), vec![0]);
        assert!(!router.is_live(1));
        router.connect(2).unwrap();
        assert_eq!(router.chain(), vec![0, 2]);
        assert_eq!(
            router.device_id(0).unwrap(),
            ids[0],
            "survivors keep their identity"
        );
        assert_eq!(router.device_id(2).unwrap(), ids[2]);

        // The tombstone is permanent: re-removal, reconnection, and re-cabling through it
        // all error; a runtime add gets a FRESH index, never the freed one.
        assert_eq!(
            router.remove_device(1).unwrap_err(),
            SlotError::Removed { index: 1 }
        );
        assert_eq!(
            router.set_chain(vec![0, 1, 2]).unwrap_err(),
            SlotError::Removed { index: 1 }
        );
        let new_index = router
            .add_device(SlotSpec {
                seed: 300,
                factory: SimFactory::Genuine,
                digest: SimFirmware::PLACEHOLDER_DIGEST,
                on_frame: Arc::new(|_, _, _| {}),
            })
            .unwrap();
        assert_eq!(new_index, 3, "a freed index is never reused");
        router.connect(new_index).unwrap();
        assert_eq!(router.chain(), vec![0, 2, 3]);
        assert!(
            !ids.contains(&router.device_id(new_index).unwrap()),
            "the new device is a new identity, not the removed one's"
        );

        // Out-of-range removal errors too (validation at the shared boundary).
        assert_eq!(
            router.remove_device(9).unwrap_err(),
            SlotError::OutOfRange { index: 9, count: 4 }
        );

        // Every mutator AND state read names the tombstone rather than acting on it,
        // returning a stale answer, or panicking.
        assert!(router.is_connected(0).unwrap());
        let tombstone = SlotError::Removed { index: 1 };
        assert_eq!(router.is_connected(1).unwrap_err(), tombstone);
        assert_eq!(router.connect(1).unwrap_err(), tombstone);
        assert_eq!(router.disconnect(1).unwrap_err(), tombstone);
        assert_eq!(
            router
                .set_firmware_digest(1, SimFirmware::PLACEHOLDER_DIGEST)
                .unwrap_err(),
            tombstone
        );
    }

    // Save/restore semantics: saving a device's state requires it DISCONNECTED (a
    // running slot's flash lives in its thread); restore is a NEW index carrying the
    // SAME identity (the flash carries its header) and the set digest; and a saved state whose
    // identity is still live in the pool is rejected — one device per identity.
    #[test]
    fn save_and_restore_preserve_identity_and_reject_duplicates() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port, specs(2, 240), vec![0, 1]);
        let id1 = router.device_id(1).unwrap();
        let junk = Sha256Digest([0x42; 32]);

        assert_eq!(
            router.save_device_state(1).unwrap_err(),
            SlotError::Connected { index: 1 },
            "a connected device cannot have its state saved"
        );
        router.disconnect(1).unwrap();
        router.set_firmware_digest(1, junk).unwrap();
        let saved = router.save_device_state(1).unwrap();
        let bytes = saved.to_bytes();

        // The identity is still live: restore must be rejected.
        let noop: FrameSink = Arc::new(|_, _, _| {});
        let dup = crate::DeviceSavedState::from_bytes(&bytes).unwrap();
        assert_eq!(
            router
                .add_device_from_saved_state(dup, noop.clone())
                .unwrap_err(),
            SlotError::IdentityInPool { id: id1 },
            "one device per identity"
        );

        router.remove_device(1).unwrap();
        let decoded = crate::DeviceSavedState::from_bytes(&bytes).unwrap();
        let restored = router.add_device_from_saved_state(decoded, noop).unwrap();
        assert_eq!(
            restored, 2,
            "restore gets a FRESH index, never the freed one"
        );
        assert_eq!(
            router.device_id(restored).unwrap(),
            id1,
            "the restored flash carries the header: the same device identity"
        );
        // The set digest travelled: re-saving the (still-disconnected) restored
        // device reads it back without needing a digest getter.
        assert_eq!(router.save_device_state(restored).unwrap().digest, junk);
        router.connect(restored).unwrap();
        assert_eq!(router.chain(), vec![0, 2]);
    }

    // The THREADED erase, end to end through the router: a device is erased in place
    // (the slot keeps running — the thread reboots inside it), so every layer that
    // reports identity has to follow the reboot. This drives the load-bearing path the
    // hand-built reboot in the lib.rs erase test cannot reach: the second boot's
    // `identity.publish`, the slot's cell, `ChainRouter::device_id`, and `insert_slot`'s
    // uniqueness check — a stale publish here would leave the router (and the tray and
    // the harness above it) naming a wiped device as its old self while the leaf tests
    // still passed.
    //
    // The final move is the acceptance the whole model rests on: the PRE-erase saved
    // state restores into the SAME pool while the erased slot is still live. It can only
    // succeed because the erased slot no longer holds that identity — the drawer copy is
    // the device the pool just lost.
    #[test]
    fn an_erased_slot_frees_its_identity_for_the_pre_erase_state() {
        // The erase prompt pages with a swipe-up and then holds; both are the real
        // widgets, driven through the real touch surface.
        const CONFIRM: (i32, i32) = (120, 215);

        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port, specs(1, 300), vec![0]);
        let mut manager = UsbSerialManager::new(Box::new(serial));

        // The coordinator's own view of who is on the wire — a factory-fresh device
        // announces (Connected) without being named, and that announce is what the app
        // keys every device record by.
        let announced = |manager: &mut UsbSerialManager, want: &dyn Fn(DeviceId) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                for change in manager.poll_ports() {
                    if let DeviceChange::Connected { id, .. } = change {
                        if want(id) {
                            return Some(id);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        };

        let id_before = router.device_id(0).unwrap();
        assert_eq!(
            announced(&mut manager, &|id| id == id_before),
            Some(id_before),
            "the device should announce itself before we erase it"
        );

        // Pocket a copy of the device as it is now (save needs it disconnected), then
        // plug it back in and erase THAT device.
        router.disconnect(0).unwrap();
        let pocketed = router.save_device_state(0).unwrap().to_bytes();
        router.connect(0).unwrap();
        // The coordinator only routes to devices it can currently SEE (a message for an
        // absent device is dropped, not queued), so wait for the replug's re-announce
        // before telling it to erase.
        assert_eq!(
            announced(&mut manager, &|id| id == id_before),
            Some(id_before),
            "the device should re-announce after being plugged back in"
        );

        manager.usb_sender().send(CoordinatorSendMessage::to(
            id_before,
            CoordinatorSendBody::DataErase,
        ));
        // Erasing is destructive, so its confirm hold is far longer than keygen's
        // (the screen asks for 8 seconds) and `hold` RELEASES at the end — a short
        // hold resets the widget's progress instead of accumulating it. Each attempt
        // pages up first, so an attempt that raced the prompt's first render simply
        // retries rather than holding on the warning page forever.
        const ERASE_HOLD: Duration = Duration::from_millis(9500);
        let input = DeviceInput::new(router.touch(0).unwrap());
        // Pump the link so the DataErase actually goes out and the prompt renders.
        {
            let until = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < until {
                let _ = manager.poll_ports();
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline && router.device_id(0).unwrap() == id_before {
            input.swipe(120, 240, 120, 80, Duration::from_millis(250));
            std::thread::sleep(Duration::from_millis(200));
            input.hold(CONFIRM.0, CONFIRM.1, ERASE_HOLD);
            let _ = manager.poll_ports();
        }

        let id_after = router.device_id(0).unwrap();
        assert_ne!(
            id_after, id_before,
            "the slot must report the identity of the device that booted after the erase"
        );
        // ...and the coordinator meets that device as a STRANGER: a new id on the wire,
        // which is why nothing it knew about the erased device can re-attach.
        assert_eq!(
            announced(&mut manager, &|id| id != id_before),
            Some(id_after),
            "the erased device must re-announce under its new identity"
        );

        // The identity the pocketed copy wants is free precisely because the erase took it
        // from slot 0: identity is checked first, so the copy is refused only as the same
        // hardware, whose factory data an erase leaves alone.
        let decoded = || crate::DeviceSavedState::from_bytes(&pocketed).unwrap();
        let noop: FrameSink = Arc::new(|_, _, _| {});
        assert_eq!(
            router
                .add_device_from_saved_state(decoded(), noop.clone())
                .unwrap_err(),
            SlotError::DsKeyInPool,
            "the pre-erase identity is free once the erase took it"
        );
        router.remove_device(0).unwrap();
        let restored = router
            .add_device_from_saved_state(decoded(), noop)
            .expect("the hardware left the bench, so its pre-erase copy can return");
        assert_eq!(
            router.device_id(restored).unwrap(),
            id_before,
            "the drawer copy is the device the pool lost"
        );
    }

    impl ChainRouter {
        fn hardware(&self, index: usize) -> SimHardware {
            self.slots.lock().unwrap()[index]
                .as_ref()
                .expect("a live slot")
                .hardware
                .clone()
        }
    }

    /// The coordinator's view of the bus: the ids on the wire it has a name for, and the
    /// ones asking for one.
    #[derive(Default, Debug)]
    struct Bus {
        named: HashSet<DeviceId>,
        unnamed: HashSet<DeviceId>,
    }

    impl Bus {
        fn pump_until(
            &mut self,
            manager: &mut UsbSerialManager,
            name_strangers: bool,
            done: impl Fn(&Self) -> bool,
        ) -> bool {
            let deadline = Instant::now() + Duration::from_secs(90);
            while Instant::now() < deadline {
                for change in manager.poll_ports() {
                    match change {
                        DeviceChange::NeedsName { id } => {
                            self.unnamed.insert(id);
                            if name_strangers {
                                manager.accept_device_name(id, "Sim".to_string());
                            }
                        }
                        DeviceChange::Registered { id, .. } => {
                            self.unnamed.remove(&id);
                            self.named.insert(id);
                        }
                        DeviceChange::Disconnected { id } => {
                            self.unnamed.remove(&id);
                            self.named.remove(&id);
                        }
                        _ => {}
                    }
                }
                if done(self) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }
    }

    // The bench wipe, over a fleet in every state a slot can be in: two connected (in an
    // order that is not index order), one unplugged, one removed. Each live device must
    // come back as the same hardware in the same place under an identity nobody has met —
    // including the unplugged one, which nothing boots unless the erase does.
    #[test]
    fn erase_all_blanks_every_live_slot_in_place() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port, specs(4, 500), vec![2, 0]);
        let mut manager = UsbSerialManager::new(Box::new(serial));
        router.remove_device(3).unwrap();
        let stale = Sha256Digest([0x42; 32]);
        router.set_firmware_digest(1, stale).unwrap();

        let ids = |router: &ChainRouter| -> Vec<DeviceId> {
            (0..3).map(|i| router.device_id(i).unwrap()).collect()
        };
        let before = ids(&router);
        let hardware: Vec<SimHardware> = (0..3).map(|i| router.hardware(i)).collect();
        let mut bus = Bus::default();
        let chained_before = HashSet::from([before[2], before[0]]);
        assert!(
            bus.pump_until(&mut manager, true, |bus| bus.named == chained_before),
            "the connected devices should register before the erase; saw {bus:?}"
        );

        router.erase_all().unwrap();

        let after = ids(&router);
        assert_eq!(
            before.iter().chain(&after).collect::<HashSet<_>>().len(),
            6,
            "every erased device is a new identity, distinct from the rest"
        );
        for (index, built) in hardware.iter().enumerate() {
            let erased = router.hardware(index);
            assert!(
                erased.same_ds_key(built),
                "device {index}: an erase leaves the eFuse keys alone"
            );
            assert_eq!(
                erased.certificate(),
                built.certificate(),
                "device {index}: an erase leaves the factory data alone"
            );
        }
        assert_eq!(
            router.chain(),
            vec![2, 0],
            "the chain is re-cabled as it was"
        );
        for index in 0..3 {
            assert_eq!(
                router.chain().contains(&index),
                router.is_powered(index),
                "device {index}: chain membership must equal power"
            );
        }
        assert_eq!(
            router.device_id(3).unwrap_err(),
            SlotError::Removed { index: 3 },
            "a removed device stays removed"
        );

        // Nothing the coordinator knew re-attaches: the names it holds are keyed by ids
        // that are gone, so the devices in their places ask for one.
        let chained_after = HashSet::from([after[2], after[0]]);
        assert!(
            bus.pump_until(&mut manager, false, |bus| bus.named.is_empty()
                && bus.unnamed == chained_after),
            "the coordinator should meet the wiped devices as strangers; saw {bus:?}"
        );

        assert_eq!(
            router.save_device_state(1).unwrap().digest,
            stale,
            "an erase leaves the firmware alone"
        );
        router.connect(1).unwrap();
        assert!(
            bus.pump_until(&mut manager, false, |bus| bus.unnamed.contains(&after[1])),
            "the unplugged device should announce the identity its slot reported straight \
             after the erase; saw {bus:?}"
        );
        assert_eq!(router.device_id(1).unwrap(), after[1]);
    }

    fn bench(specs: Vec<SlotSpec>, order: Vec<usize>) -> ChainRouter {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        ChainRouter::new(coord, port, specs, order)
    }

    fn arriving(fleet: Vec<crate::DeviceSavedState>) -> Vec<(crate::DeviceSavedState, FrameSink)> {
        fleet
            .into_iter()
            .map(|saved| (saved, Arc::new(|_, _, _| {}) as FrameSink))
            .collect()
    }

    // A fleet handed from one bench to another: the bench it leaves is emptied and closed in
    // the same step, and it arrives as it left — same devices, same chain — behind whatever
    // the new bench already had plugged in.
    #[test]
    fn a_handed_off_fleet_leaves_a_closed_bench_and_arrives_as_it_left() {
        let old = bench(specs(4, 700), vec![2, 0]);
        old.remove_device(3).unwrap();
        let ids: Vec<DeviceId> = (0..3).map(|i| old.device_id(i).unwrap()).collect();

        let fleet = old.pocket_fleet().unwrap();
        let carried: Vec<usize> = fleet.devices.iter().map(|(index, _)| *index).collect();
        assert_eq!(
            carried,
            vec![0, 1, 2],
            "every device still on the bench is carried, the removed one is not"
        );
        assert_eq!(fleet.chain, vec![2, 0]);
        assert!(old.chain().is_empty());
        assert!((0..3).all(|index| !old.is_live(index)));

        // Nothing may now happen on the old bench that the hand-off did not carry.
        assert_eq!(old.set_chain(vec![]).unwrap_err(), SlotError::HandedOff);
        assert_eq!(old.erase_all().unwrap_err(), SlotError::HandedOff);
        assert_eq!(
            old.add_device(specs(1, 750).remove(0)).unwrap_err(),
            SlotError::HandedOff
        );
        assert_eq!(old.pocket_fleet().unwrap_err(), SlotError::HandedOff);
        assert_eq!(
            old.connect(0).unwrap_err(),
            SlotError::Removed { index: 0 },
            "a carried device is gone from here"
        );

        let new = bench(specs(1, 800), vec![0]);
        let devices = fleet.devices.into_iter().map(|(_, saved)| saved).collect();
        let indices = new.restore_fleet(arriving(devices), fleet.chain).unwrap();
        assert_eq!(indices, vec![1, 2, 3]);
        assert_eq!(
            new.chain(),
            vec![0, 3, 1],
            "the carried chain, in its order, behind the device already plugged in"
        );
        for (was, &now) in indices.iter().enumerate() {
            assert_eq!(
                new.device_id(now).unwrap(),
                ids[was],
                "device {was} arrives as itself"
            );
        }
        for index in 0..4 {
            assert_eq!(
                new.chain().contains(&index),
                new.is_powered(index),
                "device {index}: chain membership must equal power"
            );
        }
    }

    // A fleet is admitted whole. One device that may not join — here a second copy of one
    // already arriving — keeps every one of them off the bench, so nothing can be left
    // half-restored for a retry to collide with.
    #[test]
    fn a_fleet_arrives_whole_or_not_at_all() {
        let old = bench(specs(2, 820), vec![0, 1]);
        let first = old.device_id(0).unwrap();
        let fleet = old.pocket_fleet().unwrap();
        let bytes: Vec<Vec<u8>> = fleet
            .devices
            .iter()
            .map(|(_, saved)| saved.to_bytes())
            .collect();
        let copy = |nth: usize| crate::DeviceSavedState::from_bytes(&bytes[nth]).unwrap();

        let new = bench(vec![], vec![]);
        assert_eq!(
            new.restore_fleet(arriving(vec![copy(0), copy(1), copy(0)]), vec![])
                .unwrap_err(),
            SlotError::IdentityInPool { id: first }
        );
        assert_eq!(
            new.restore_fleet(arriving(vec![copy(0)]), vec![1])
                .unwrap_err(),
            SlotError::OutOfRange { index: 1, count: 1 }
        );
        assert_eq!(
            new.restore_fleet(arriving(vec![copy(0)]), vec![0, 0])
                .unwrap_err(),
            SlotError::ListedTwice { index: 0 }
        );
        assert!(
            !new.is_live(0),
            "a refused fleet leaves the bench as it found it"
        );

        assert_eq!(
            new.restore_fleet(arriving(vec![copy(0), copy(1)]), vec![1, 0])
                .unwrap(),
            vec![0, 1]
        );
        assert_eq!(new.chain(), vec![1, 0]);
        assert_eq!(
            new.restore_fleet(arriving(vec![copy(0)]), vec![])
                .unwrap_err(),
            SlotError::IdentityInPool { id: first },
            "and a fleet cannot arrive twice"
        );
    }

    // A connect that reaches the router first is acknowledged, so the hand-off has to carry
    // it: the hand-off waits for it and reports the device as chained. The same connect
    // arriving after the hand-off is refused instead (the test above). What cannot happen
    // is the third outcome — acknowledged, and then missing from what was handed over.
    #[test]
    fn a_connect_that_beats_the_hand_off_is_carried_by_it() {
        let router = Arc::new(bench(specs(2, 840), vec![0]));

        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        router.set_publish_hook(Arc::new(move || {
            if std::thread::current().name() == Some("connect") {
                tx.lock().unwrap().send(()).unwrap();
                std::thread::sleep(Duration::from_millis(80));
            }
        }));
        let connect = std::thread::Builder::new()
            .name("connect".into())
            .spawn({
                let router = router.clone();
                move || router.connect(1)
            })
            .unwrap();
        rx.recv().unwrap();
        let hand_off = std::thread::Builder::new()
            .name("hand-off".into())
            .spawn({
                let router = router.clone();
                move || router.pocket_fleet()
            })
            .unwrap();

        connect
            .join()
            .unwrap()
            .expect("the connect reached the router first, so it is acknowledged");
        let fleet = hand_off.join().unwrap().unwrap();
        assert_eq!(
            fleet.chain,
            vec![0, 1],
            "an acknowledged connect is in the chain that was handed over"
        );
    }

    // A re-cable that arrives while an erase holds the router waits behind it: its order is
    // the one that stands, power matches it, and the two do not deadlock.
    //
    // This does NOT show that nothing can land between the erase's un-cable and its re-cable.
    // A gap there would be zero-width and the mutex is unfair, so the parked re-cable would
    // lose that race anyway. That property rests on `erase_all` holding one `slots` guard.
    #[test]
    fn a_recable_queued_behind_an_erase_lands_after_it() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = Arc::new(ChainRouter::new(coord, port, specs(3, 600), vec![0, 1, 2]));

        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        router.set_publish_hook(Arc::new(move || {
            if std::thread::current().name() == Some("erase-all") {
                let _ = tx.lock().unwrap().send(());
                std::thread::sleep(Duration::from_millis(80));
            }
        }));

        let erase = std::thread::Builder::new()
            .name("erase-all".into())
            .spawn({
                let router = router.clone();
                move || router.erase_all().unwrap()
            })
            .unwrap();

        rx.recv().unwrap();
        let recable = std::thread::Builder::new()
            .name("recable".into())
            .spawn({
                let router = router.clone();
                move || router.set_chain(vec![1]).unwrap()
            })
            .unwrap();

        erase.join().unwrap();
        recable.join().unwrap();

        assert_eq!(
            router.chain(),
            vec![1],
            "the re-cable ran after the whole erase, so its order stands"
        );
        for index in 0..3 {
            assert_eq!(
                router.chain().contains(&index),
                router.is_powered(index),
                "device {index}: chain membership must equal power"
            );
        }
    }

    // Identity comes from the FLASH HEADER, minted per boot — so a blank device is
    // never a duplicate of anything, whatever seed it is built with (the seed only
    // fixes the efuse-analog keys). Two blank adds sharing a seed are two distinct
    // devices, exactly as two freshly-flashed boards are.
    #[test]
    fn blank_devices_are_distinct_even_with_the_same_seed() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port, specs(1, 260), vec![0]);

        let noop: FrameSink = Arc::new(|_, _, _| {});
        // "Another session's" BLANK device, imported at the seed a fresh add also uses.
        let imported = crate::DeviceSavedState {
            hardware: SimHardware::provision(261, 1, SimFactory::Genuine),
            digest: SimFirmware::PLACEHOLDER_DIGEST,
            flash: RamFlash::new(),
        };
        let restored = router
            .add_device_from_saved_state(imported, noop.clone())
            .unwrap();
        let fresh = router
            .add_device(SlotSpec {
                seed: 261,
                factory: SimFactory::Genuine,
                digest: SimFirmware::PLACEHOLDER_DIGEST,
                on_frame: noop,
            })
            .expect("a blank device cannot collide with anything");

        let ids = [
            router.device_id(0).unwrap(),
            router.device_id(restored).unwrap(),
            router.device_id(fresh).unwrap(),
        ];
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            3,
            "every blank boot mints its own identity: {ids:?}"
        );
    }

    // A DS key is a piece of hardware, so devices sharing a seed are still distinct hardware: two
    // live devices never hold the same key, certificate or serial.
    #[test]
    fn devices_sharing_a_seed_hold_distinct_factory_data() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let same_seed = (0..2)
            .map(|_| SlotSpec {
                seed: 265,
                factory: SimFactory::Genuine,
                digest: SimFirmware::PLACEHOLDER_DIGEST,
                on_frame: Arc::new(|_, _, _| {}),
            })
            .collect();
        let router = ChainRouter::new(coord, port, same_seed, vec![0, 1]);
        let added = router
            .add_device(SlotSpec {
                seed: 265,
                factory: SimFactory::Genuine,
                digest: SimFirmware::PLACEHOLDER_DIGEST,
                on_frame: Arc::new(|_, _, _| {}),
            })
            .unwrap();

        let devices = [
            router.hardware(0),
            router.hardware(1),
            router.hardware(added),
        ];
        for (i, a) in devices.iter().enumerate() {
            for b in &devices[i + 1..] {
                assert!(!a.same_ds_key(b), "two live devices hold one DS key");
                assert_ne!(a.certificate(), b.certificate());
            }
        }
    }

    // Factory data is written once and travels with the device: a restored device is the same
    // hardware, so it keeps its key and certificate, and a device added while it was away is other
    // hardware that never holds its key.
    #[test]
    fn a_device_restored_after_another_was_added_keeps_its_own_factory_data() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port, specs(1, 270), vec![]);
        let saved = router.save_device_state(0).unwrap().to_bytes();
        let pocketed = router.hardware(0);
        router.remove_device(0).unwrap();

        let noop: FrameSink = Arc::new(|_, _, _| {});
        let added = router
            .add_device(SlotSpec {
                seed: 270,
                factory: SimFactory::Genuine,
                digest: SimFirmware::PLACEHOLDER_DIGEST,
                on_frame: noop.clone(),
            })
            .unwrap();
        let restored = router
            .add_device_from_saved_state(crate::DeviceSavedState::from_bytes(&saved).unwrap(), noop)
            .expect("the device added while it was away holds a key of its own");

        assert!(router.hardware(restored).same_ds_key(&pocketed));
        assert_eq!(
            router.hardware(restored).certificate(),
            pocketed.certificate()
        );
        assert!(!router.hardware(added).same_ds_key(&pocketed));
    }

    // The uniqueness guard's real job: the SAME saved state carries the same flash
    // header, so restoring it twice would put one device in the pool twice — a
    // duplicate in every coordinator map keyed by identity.
    #[test]
    fn the_same_saved_state_cannot_be_restored_twice() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port, specs(1, 262), vec![]);

        let saved = router.save_device_state(0).unwrap();
        let bytes = saved.to_bytes();
        let noop: FrameSink = Arc::new(|_, _, _| {});
        let id0 = router.device_id(0).unwrap();

        let decoded = crate::DeviceSavedState::from_bytes(&bytes).unwrap();
        assert_eq!(
            router
                .add_device_from_saved_state(decoded, noop.clone())
                .unwrap_err(),
            SlotError::IdentityInPool { id: id0 },
            "the original is still in the pool"
        );

        // Once the original leaves the pool, its identity is free again.
        router.remove_device(0).unwrap();
        let decoded = crate::DeviceSavedState::from_bytes(&bytes).unwrap();
        let restored = router
            .add_device_from_saved_state(decoded, noop)
            .expect("the identity is no longer live");
        assert_eq!(router.device_id(restored).unwrap(), id0);
    }

    // Removal is ONE slots-held transaction: a concurrent connect racing into the gap
    // between "un-cable" and "tombstone" would republish the device and leave the
    // forwarding loop dereferencing a dead link. The remover parks at the publish point
    // (still holding `slots`); the reconnector is released into that pause and must
    // BLOCK until removal completes, then observe the tombstone — never a half-removed
    // device in the chain.
    #[test]
    fn remove_racing_reconnect_cannot_republish_the_device() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = Arc::new(ChainRouter::new(coord, port, specs(2, 220), vec![0, 1]));

        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        router.set_publish_hook(Arc::new(move || {
            if std::thread::current().name() == Some("remover") {
                let _ = tx.lock().unwrap().send(());
                std::thread::sleep(Duration::from_millis(80));
            }
        }));

        let remover = std::thread::Builder::new()
            .name("remover".into())
            .spawn({
                let router = router.clone();
                move || router.remove_device(1)
            })
            .unwrap();

        rx.recv().unwrap();
        let reconnector = std::thread::Builder::new()
            .name("reconnector".into())
            .spawn({
                let router = router.clone();
                move || router.connect(1)
            })
            .unwrap();

        remover.join().unwrap().unwrap();
        assert_eq!(
            reconnector.join().unwrap().unwrap_err(),
            SlotError::Removed { index: 1 },
            "the racing connect must observe the completed removal"
        );
        assert!(!router.is_live(1));
        assert_eq!(router.chain(), vec![0]);
        // The forwarding loop survived (a dead-link dereference would have poisoned it):
        // the chain still re-cables and the surviving device still answers.
        router.set_chain(vec![]).unwrap();
        router.set_chain(vec![0]).unwrap();
        let _ = router.device_id(0).unwrap();
    }

    // The canonical chain operations: connect plugs into the tail; disconnect cuts the
    // daisy chain at the device, dropping it AND everything downstream (a pulled device
    // takes its subtree with it) — never a gap-close.
    #[test]
    fn connect_appends_and_disconnect_cuts_downstream() {
        let coord = host();
        let serial = VirtualSerial::single("sim-device-0", coord.clone());
        let port = serial.connection();
        let router = ChainRouter::new(coord, port.clone(), specs(4, 80), vec![0, 1, 2, 3]);

        // Disconnect the middle device: it and everything downstream (2, 3) fall off.
        router.disconnect(1).unwrap();
        assert_eq!(router.chain(), vec![0]);

        // Disconnecting a device that isn't connected is a no-op.
        router.disconnect(2).unwrap();
        assert_eq!(router.chain(), vec![0]);

        // Connect appends to the tail (no-op if already connected).
        router.connect(2).unwrap();
        router.connect(0).unwrap();
        router.connect(3).unwrap();
        assert_eq!(router.chain(), vec![0, 2, 3]);

        // Disconnecting the head cuts the whole chain — and the port, which models the
        // head's cable, must STAY down (the head-swap reconnect pulse must not revive a
        // port with nothing behind it) until a head returns.
        router.disconnect(0).unwrap();
        assert_eq!(router.chain(), Vec::<usize>::new());
        assert!(!port.is_connected(), "no head, no port");
        std::thread::sleep(RECABLE_DOWN * 2);
        assert!(
            !port.is_connected(),
            "an empty chain never reconnects the port"
        );
        router.connect(3).unwrap();
        assert!(
            wait_until(|| port.is_connected()),
            "a new head brings the port back up"
        );
    }
}
