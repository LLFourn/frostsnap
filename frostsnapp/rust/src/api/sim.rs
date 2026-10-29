//! FRB types backing the **debug-only** virtual-device simulator (see
//! [`super::init::Api::load_sim`]). A [`DevicePool`] owns the host-side virtual
//! device thread(s) and hands Dart [`SimDevice`] handles: each streams the device
//! framebuffer ([`SimFrame`]) and accepts injected touches. Production paths never reach
//! these.

use crate::frb_generated::StreamSink;
use anyhow::Context;
use flutter_rust_bridge::frb;
use frostsnap_coordinator::{FirmwareBin, ValidatedFirmwareBin};
pub use frostsnap_virtual_device::SimFactory;
use frostsnap_virtual_device::{
    record_on_device, type_on_device, BackupTarget, ChainRouter, DeviceInput, FrameSink, Point,
    SharedFramebuffer, SlotError, SlotSpec, TouchEvent, TouchGesture, TouchQueue,
};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// A structurally-valid ESP firmware image, used only so the simulator is
/// self-contained: real builds embed firmware via `BUNDLE_FIRMWARE`, but the sim has no
/// real firmware. The coordinator treats this as the latest firmware; up-to-date virtual
/// devices announce its digest, and stale ones get offered it as THE upgrade — the bytes
/// really stream to (and through) the devices, so it spans 32 transfer chunks (128 KiB)
/// to make the upgrade progress UI visibly animate instead of completing in one frame.
/// Layout: the 24+8-byte ESP image/segment headers (`0xE9` magic, one segment filling
/// the rest, no appended digest) plus the 16-byte checksum tail `firmware_size` expects.
const SIM_FIRMWARE_IMAGE_LEN: usize = 32 * 4096;

static SIM_FIRMWARE_IMAGE: [u8; SIM_FIRMWARE_IMAGE_LEN] = {
    let mut img = [0u8; SIM_FIRMWARE_IMAGE_LEN];
    img[0] = 0xE9; // ESP_MAGIC
    img[1] = 1; // segment_count
                // Segment 0 length (u32 LE at offset 28; addr at 24): everything after
                // the 32 header bytes, minus the 16-byte checksum tail the size parser
                // accounts for.
    let seg_len = (SIM_FIRMWARE_IMAGE_LEN - 32 - 16) as u32;
    img[28] = seg_len as u8;
    img[29] = (seg_len >> 8) as u8;
    img[30] = (seg_len >> 16) as u8;
    img[31] = (seg_len >> 24) as u8;
    img
};

/// The simulator's self-contained firmware bin. Validation succeeds because the image is
/// a structurally-valid *unsigned* ESP image (`firmware_size == total_size`), which skips
/// the known-versions check. `load_sim` seeds this as the coordinator's latest firmware
/// and announces [`ValidatedFirmwareBin::digest`] from the virtual device.
pub(crate) fn sim_firmware_bin() -> ValidatedFirmwareBin {
    FirmwareBin::new(&SIM_FIRMWARE_IMAGE)
        .validate()
        .expect("sim firmware image is a valid unsigned ESP image")
}

/// One rendered device frame, RGBA8888, for streaming to the Flutter tray.
#[derive(Clone)]
pub struct SimFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// A device frame with the moment it was rendered, as [`DevicePool::now_micros`] reads time.
#[derive(Clone)]
pub struct StampedFrame {
    /// Increases with every frame the device renders.
    pub seq: u64,
    pub rendered_at_micros: u64,
    pub frame: SimFrame,
}

/// A poll of a device's latest frame.
pub enum FrameRead {
    Unchanged,
    New(StampedFrame),
    Removed,
}

static CLOCK_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_micros() -> u64 {
    CLOCK_EPOCH.elapsed().as_micros() as u64
}

/// What a device's `on_frame` publishes: the tray's stream, and the latest frame for readers
/// that must not take the stream over.
#[derive(Default)]
pub(crate) struct FrameFeed {
    sink: Mutex<Option<StreamSink<SimFrame>>>,
    latest: Mutex<Option<StampedFrame>>,
}

impl FrameFeed {
    fn since(&self, seen: u64) -> Option<StampedFrame> {
        self.latest
            .lock()
            .unwrap()
            .as_ref()
            .filter(|latest| latest.seq > seen)
            .cloned()
    }
}

#[frb(mirror(SimFactory))]
pub enum _SimFactory {
    Genuine,
    Untrusted,
    Blank,
}

/// A handle to one host virtual device. Cheaply cloneable (its state is `Arc`-backed),
/// so the pool can hand out copies that all drive the same underlying device thread.
#[derive(Clone)]
#[frb(opaque)]
pub struct SimDevice {
    number: u32,
    /// The router slot index. Numbers are session-scoped labels that survive app
    /// generations (a restarted generation seeds a number base), so index and
    /// number-1 diverge — the index is carried, never derived.
    index: usize,
    feed: Arc<FrameFeed>,
    // The shared chain config (single source of truth): "connected" == this device's
    // number is in the chain. Per-device connect/disconnect are thin edits to that one
    // ordered list via [`ChainRouter::set_chain`] — no separate per-device state.
    router: Arc<ChainRouter>,
}

impl SimDevice {
    /// This device's 1-based position in the pool — a short, stable label for the tray
    /// and the device-channel selector, in place of the opaque [`SimDevice::id`].
    #[frb(sync)]
    pub fn number(&self) -> u32 {
        self.number
    }

    /// This device's router index. Liveness is NOT checked here — each behavioral
    /// method fetches its resource through the router's atomic live-slot accessors,
    /// so the check and the acquisition are one step (a check-then-use split would
    /// let a concurrent removal turn the promised clear error into a panic).
    fn index(&self) -> usize {
        self.index
    }

    /// Translate a router [`SlotError`] about THIS device into number-speak.
    fn slot_err(&self, e: SlotError) -> anyhow::Error {
        describe_slot_error(e, |index| (index == self.index).then_some(self.number))
    }

    /// The live touch queue, or the tombstone error.
    fn live_touch(&self) -> anyhow::Result<TouchQueue> {
        self.router
            .touch(self.index())
            .map_err(|e| self.slot_err(e))
    }

    /// The live framebuffer, or the tombstone error.
    fn live_framebuffer(&self) -> anyhow::Result<SharedFramebuffer> {
        self.router
            .framebuffer(self.index())
            .map_err(|e| self.slot_err(e))
    }

    /// The live observation, or the tombstone error.
    fn live_observation(&self) -> anyhow::Result<frostsnap_virtual_device::SimObservation> {
        self.router
            .observation(self.index())
            .map_err(|e| self.slot_err(e))
    }

    /// This device's CURRENT id, read live from the router: an erase re-inits the
    /// flash header the id derives from, so the device that comes back after one is a
    /// different device — a cached id would keep naming the erased one.
    #[frb(sync)]
    pub fn id(&self) -> anyhow::Result<String> {
        Ok(self
            .router
            .device_id(self.index())
            .map_err(|e| self.slot_err(e))?
            .to_string())
    }

    /// Register the sink the device thread pushes [`SimFrame`]s into (its `on_frame`
    /// closure, set up in `load_sim`, writes into this same `Arc`). Immediately replays
    /// the *current* framebuffer so the tray paints at once — the device may have
    /// cleared its initial dirty flag before Dart subscribed, so waiting for the next
    /// redraw would otherwise leave the cell blank.
    pub fn frames(&self, sink: StreamSink<SimFrame>) -> anyhow::Result<()> {
        // A REMOVED device produces no frames rather than an error: the pool can remove one at any
        // moment, so a subscriber cannot avoid that race, and erroring reaches the app as an
        // UNCAUGHT async error — a crash report for an ordinary lifecycle event. Dropping the sink
        // closes the stream, which is what "there is nothing to show" should look like.
        //
        // ONLY removal. Every other slot error means the router is in a state nobody intended, and
        // turning those into an empty stream would give a frozen device screen and a green test —
        // the hidden-failure class this harness exists to end.
        let framebuffer = match self.router.framebuffer(self.index()) {
            Ok(framebuffer) => framebuffer,
            Err(SlotError::Removed { .. }) => return Ok(()),
            Err(e) => return Err(self.slot_err(e)),
        };
        let (width, height, data) = framebuffer.export_rgba();
        let _ = sink.add(SimFrame {
            width,
            height,
            data,
        });
        *self.feed.sink.lock().unwrap() = Some(sink);
        Ok(())
    }

    /// Snapshot the CURRENT framebuffer WITHOUT touching the frame stream — backs the app-channel
    /// `device-screen` endpoint. Unlike [`frames`], which installs its sink into the single
    /// sink slot (so a one-shot read there would hijack the live tray subscriber), this
    /// reads the shared framebuffer directly, exactly like the host socket's `save_png`.
    #[frb(sync)]
    pub fn snapshot(&self) -> anyhow::Result<SimFrame> {
        let (width, height, data) = self.live_framebuffer()?.export_rgba();
        Ok(SimFrame {
            width,
            height,
            data,
        })
    }

    /// The device's latest rendered frame if its `seq` is past `seen`. Recording polls this, so
    /// the stamp is the render time however late the poll is.
    #[frb(sync)]
    pub fn frame_since(&self, seen: u64) -> anyhow::Result<FrameRead> {
        match self.router.framebuffer(self.index()) {
            Ok(_) => {}
            Err(SlotError::Removed { .. }) => return Ok(FrameRead::Removed),
            Err(e) => return Err(self.slot_err(e)),
        }
        Ok(match self.feed.since(seen) {
            Some(latest) => FrameRead::New(latest),
            None => FrameRead::Unchanged,
        })
    }

    /// Inject a touch into the running device — drives the real `FrostyUi` widget tree
    /// exactly as the hardware touch controller does.
    #[frb(sync)]
    pub fn touch(&self, x: u16, y: u16, lift_up: bool) -> anyhow::Result<()> {
        self.live_touch()?.push(TouchEvent {
            point: Point::new(x as i32, y as i32),
            lift_up,
            gesture: TouchGesture::None,
        });
        Ok(())
    }

    /// Inject a SWIPE from `(x1,y1)` to `(x2,y2)` over `ms`. Runs through the SAME gesture-
    /// inferring path the device channel/CLI use ([`DeviceInput::swipe`]), so the synthesized
    /// `SlideUp`/`SlideDown` is exactly what the CST816S would report and the widget tree's
    /// vertical-drag handling fires. NOT `#[frb(sync)]`: it emits intermediate move events across
    /// `ms` of wall-clock, so it runs off the UI isolate.
    pub fn swipe(&self, x1: u16, y1: u16, x2: u16, y2: u16, ms: u32) -> anyhow::Result<()> {
        DeviceInput::new(self.live_touch()?).swipe(
            x1 as i32,
            y1 as i32,
            x2 as i32,
            y2 as i32,
            Duration::from_millis(ms as u64),
        );
        Ok(())
    }

    /// The WHOLE "write it down" half in one call: wait for this device's display-backup
    /// screen, capture its full text, then drive the real paged display (page swipes +
    /// the final hold-to-confirm, widget-owned geometry) until the device's own
    /// `BackupRecorded` fires for this display run. Returns the text — feed it to
    /// [`type_backup`](Self::type_backup) for the entry half. Blocking (~40 s); NOT
    /// `#[frb(sync)]`.
    pub fn record_backup(&self) -> anyhow::Result<String> {
        Ok(record_on_device(
            &DeviceInput::new(self.live_touch()?),
            &self.live_observation()?,
            Duration::from_secs(120),
        )?)
    }

    /// Advance the paged backup display one page. The swipe span comes from the display
    /// widget's own geometry contract — callers never supply device pixels. NOT
    /// `#[frb(sync)]` (emits a real swipe over wall-clock).
    pub fn backup_display_next(&self) -> anyhow::Result<()> {
        DeviceInput::new(self.live_touch()?).backup_display_next();
        Ok(())
    }

    /// Hold the backup display's confirmation control long enough to confirm (fires the
    /// device's `BackupRecorded`); the point is probed from the confirmation page's own
    /// hit-testing. Blocks for the hold duration (~2.6 s); NOT `#[frb(sync)]`.
    pub fn backup_display_confirm(&self) -> anyhow::Result<()> {
        DeviceInput::new(self.live_touch()?).backup_display_confirm();
        Ok(())
    }

    /// The full text (`#N WORD1 … WORD25`) of the backup this device is currently
    /// DISPLAYING — privileged read-only sim observation of the display-backup screen,
    /// independent of which page is visible (the pen-and-paper analog). Errors when the
    /// device isn't showing a backup.
    #[frb(sync)]
    pub fn displayed_backup(&self) -> anyhow::Result<String> {
        self.live_observation()?
            .displayed_backup()
            .ok_or_else(|| anyhow::anyhow!("device {} is not displaying a backup", self.number))
    }

    /// Type a full backup (`#N WORD1 … WORD25`, case-insensitive) on this device's
    /// backup-entry screen as REAL touches: share index on the numeric keyboard, letters
    /// on the BIP39-constrained alphabetic keyboard (scrolling as needed), a word-selector
    /// tap per word. The words must exist on the BIP39 list (nothing else is typeable);
    /// checksum validity is judged by the device itself — a checksum-invalid set types
    /// through and errors. Blocking for the duration of the typing (~a minute); NOT
    /// `#[frb(sync)]`, so it runs off the UI isolate.
    pub fn type_backup(&self, text: String) -> anyhow::Result<()> {
        let target = BackupTarget::parse(&text)?;
        type_on_device(
            &DeviceInput::new(self.live_touch()?),
            &self.live_observation()?,
            &target,
            Duration::from_secs(300),
        )?;
        Ok(())
    }
}

/// A device's [`FrameFeed`] and the `on_frame` closure that publishes into it. Shared by
/// `load_sim` and [`DevicePool::add_device`].
pub(crate) fn make_frame_sink() -> (Arc<FrameFeed>, FrameSink) {
    let feed = Arc::new(FrameFeed::default());
    let on_frame_feed = feed.clone();
    let on_frame: FrameSink = Arc::new(move |width, height, data| {
        let rendered_at_micros = now_micros();
        let frame = SimFrame {
            width,
            height,
            data,
        };
        if let Some(sink) = &*on_frame_feed.sink.lock().unwrap() {
            let _ = sink.add(frame.clone());
        }
        let mut latest = on_frame_feed.latest.lock().unwrap();
        let seq = latest.as_ref().map_or(1, |latest| latest.seq + 1);
        *latest = Some(StampedFrame {
            seq,
            rendered_at_micros,
            frame,
        });
    });
    (feed, on_frame)
}

/// Build the Dart [`SimDevice`] handle for the router slot at `index` (1-based device number =
/// `index + 1`), wired to that slot's STABLE handles + the shared router. Shared by `load_sim`
/// (initial fleet) and [`DevicePool::add_device`]. Devices are driven over the app channel (the
/// harness drives this handle via FRB); there is no host socket.
pub(crate) fn build_device(
    router: &Arc<ChainRouter>,
    number: u32,
    index: usize,
    feed: Arc<FrameFeed>,
) -> SimDevice {
    SimDevice::new(number, index, feed, router.clone())
}

/// The pool's explicit number allocation state (see the `numbering` field).
struct Numbering {
    /// The number the NEXT added device receives — monotonic, never reused.
    next: u32,
    /// Router index -> logical number. Tombstoned slots KEEP their entry: their label
    /// outlives them, so errors about a removed slot still name the right device.
    by_index: Vec<u32>,
}

impl Numbering {
    /// Number the slot the router just published at `index`, keeping `by_index` in
    /// lockstep with the router's slot count.
    fn allocate(&mut self, index: usize) -> u32 {
        debug_assert_eq!(
            self.by_index.len(),
            index,
            "pool numbering and router slots agree"
        );
        let number = self.next;
        self.next += 1;
        self.by_index.push(number);
        number
    }

    /// A router [`SlotError`] in the pool's language: logical device numbers, not slot
    /// indices.
    fn describe(&self, e: SlotError) -> anyhow::Error {
        describe_slot_error(e, |index| self.by_index.get(index).copied())
    }
}

/// Render a router [`SlotError`] with logical device-number labels. `number_of_index`
/// returns the label for a slot the caller knows, `None` for one it doesn't (which
/// would mean pool/router numbering disagree — labeled honestly as a slot).
fn describe_slot_error(
    e: SlotError,
    number_of_index: impl Fn(usize) -> Option<u32>,
) -> anyhow::Error {
    let label = |index: usize| match number_of_index(index) {
        Some(number) => format!("device {number}"),
        None => format!("device slot {index}"),
    };
    match e {
        SlotError::Removed { index } => anyhow::anyhow!("{} was removed", label(index)),
        SlotError::OutOfRange { index, count } => {
            anyhow::anyhow!("no {} (the router has {count} slots)", label(index))
        }
        SlotError::ListedTwice { index } => {
            anyhow::anyhow!("{} listed more than once", label(index))
        }
        SlotError::Connected { index } => anyhow::anyhow!(
            "{} is connected; unplug it before saving its state",
            label(index)
        ),
        SlotError::IdentityInPool { id } => {
            anyhow::anyhow!("a device with identity {id} is already in the pool")
        }
        e @ (SlotError::DsKeyInPool | SlotError::HandedOff) => anyhow::anyhow!("{e}"),
    }
}

/// Owns the host virtual device fleet (via the [`ChainRouter`], which holds each device's
/// power slot) and the Dart-facing [`SimDevice`] handles. The fleet is growable at runtime
/// ([`add_device`](Self::add_device)). Dropping the pool drops the last router reference,
/// which stops the forwarding thread and powers off every device.
#[frb(opaque)]
pub struct DevicePool {
    // The base seed needed to mint the NEXT device: its seed is `seed + index`, so add_device
    // builds one exactly as load_sim does.
    seed: u64,
    // The single source of truth: owns each device's power slot (flash + peripherals) and the
    // chain order, where chain membership IS power. The fleet grows via ChainRouter::add_device.
    router: Arc<ChainRouter>,
    // The Dart [`SimDevice`] handles (1-based device order), interior-mutable so add_device grows
    // them in lockstep with the router. Every FLEET mutation (add, restore, remove) holds this
    // lock for its whole transaction — a removal interleaving between a concurrent add's
    // router-publish and its handle-build/connect would tombstone the in-flight slot.
    handles: Mutex<Vec<SimDevice>>,
    // The pool OWNS the number-to-slot allocation: numbers are SESSION-scoped labels
    // that survive app generations (a relaunched generation is born numbering from where
    // the previous one stopped, see [`new`](Self::new)), so they are allocated explicitly —
    // never derived from router position, which is not where a later generation starts.
    numbering: Mutex<Numbering>,
    /// Where the session's next number is kept for `restartApp`, which reads it after the old
    /// generation has exited — so a restart never needs an answer from an app that may be wedged.
    counter_file: Option<PathBuf>,
    /// Test-only seam: invoked between the router publish and the handle build inside the
    /// add and fleet-restore paths (still holding `handles`), so a test can prove a
    /// concurrent remove cannot interleave there, nor a reader see half of it.
    #[cfg(test)]
    insertion_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl DevicePool {
    /// `handles` are the fleet the app starts with, numbered from `first_number` in order.
    ///
    /// The numbering starts where the launcher says, not at 1: an app relaunched within a
    /// session continues that session's numbers, and has to from its first device — a
    /// number already handed out could not be taken back and given a later start.
    pub(crate) fn new(
        seed: u64,
        router: Arc<ChainRouter>,
        handles: Vec<SimDevice>,
        counter_file: Option<PathBuf>,
        first_number: u32,
    ) -> anyhow::Result<Self> {
        if first_number == 0 {
            anyhow::bail!("device numbers are 1-based, got 0");
        }
        let next = first_number + handles.len() as u32;
        let pool = Self {
            seed,
            router,
            handles: Mutex::new(handles),
            numbering: Mutex::new(Numbering {
                next,
                by_index: (first_number..next).collect(),
            }),
            counter_file,
            #[cfg(test)]
            insertion_hook: Mutex::new(None),
        };
        pool.persist_next(next)?;
        Ok(pool)
    }

    /// Record the session's next number. Always written BEFORE the number it covers is handed
    /// out, so the file is never behind a number in use: a failure after it leaves a gap, never a
    /// reuse. Written whole and renamed into place, so a reader after a kill sees the old number or
    /// the new one.
    fn persist_next(&self, next: u32) -> anyhow::Result<()> {
        let Some(file) = &self.counter_file else {
            return Ok(());
        };
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, next.to_string())
            .and_then(|()| std::fs::rename(&tmp, file))
            .with_context(|| format!("could not record the next device number in {file:?}"))
    }

    /// [`persist_next`](Self::persist_next) for the number about to be allocated.
    fn reserve_number(&self) -> anyhow::Result<()> {
        let next = self.numbering.lock().unwrap().next;
        self.persist_next(next + 1)
    }

    /// For an arrival to call under its `handles` hold, BEFORE it reserves a number. The
    /// router would refuse it anyway once the fleet has been handed off, but only after the
    /// reservation moved the recorded next number — which is the number this app's
    /// replacement is launched with.
    fn refuse_if_handed_off(&self) -> anyhow::Result<()> {
        if self.router.is_handed_off() {
            return Err(self.slot_err(SlotError::HandedOff));
        }
        Ok(())
    }

    /// [`Numbering::allocate`] for a caller that does not already hold `numbering`. Locks
    /// it under the caller's `handles` hold (the one fleet-mutation lock order).
    fn allocate_number(&self, index: usize) -> u32 {
        self.numbering.lock().unwrap().allocate(index)
    }

    fn number_of(&self, index: usize) -> u32 {
        self.numbering.lock().unwrap().by_index[index]
    }

    fn index_of(&self, number: u32) -> anyhow::Result<usize> {
        self.numbering
            .lock()
            .unwrap()
            .by_index
            .iter()
            .position(|&n| n == number)
            .ok_or_else(|| anyhow::anyhow!("no device {number} in this app generation"))
    }

    /// [`Numbering::describe`] for a caller that does not already hold `numbering`.
    fn slot_err(&self, e: SlotError) -> anyhow::Error {
        self.numbering.lock().unwrap().describe(e)
    }

    #[cfg(test)]
    fn fire_insertion_hook(&self) {
        let hook = self.insertion_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(not(test))]
    fn fire_insertion_hook(&self) {}

    pub fn devices(&self) -> Vec<SimDevice> {
        let handles = self.handles.lock().unwrap();
        handles
            .iter()
            .filter(|device| self.router.is_live(device.index))
            .cloned()
            .collect()
    }

    /// Remove device `number` from the fleet: disconnect (its daisy-chain downstream
    /// falls off) and free the slot. The number is TOMBSTONED — never reused, so the
    /// surviving devices keep theirs — and every later operation on it errors. Removal
    /// drops the device's flash: save its state first if it matters.
    pub fn remove_device(&self, number: u32) -> anyhow::Result<()> {
        // Fleet mutations serialize on `handles` (see the field doc): without this, a
        // removal could tombstone a slot a concurrent add has published but not yet
        // built its handle for.
        let _handles = self.handles.lock().unwrap();
        let index = self.index_of(number)?;
        self.router
            .remove_device(index)
            .map_err(|e| self.slot_err(e))
    }

    /// Add a virtual device to the fleet at runtime and return its handle. Grows the router (a
    /// new powered-off slot), then plugs it into the chain TAIL via [`ChainRouter::connect`] so it
    /// enumerates to the coordinator like a real hot-plug. The device number is the next contiguous
    /// value (the fleet only ever grows). Always factory-fresh (the bundled digest);
    /// make it stale afterwards with [`SimDevice::set_firmware_digest`]. Factory-fresh
    /// means a NEW identity — minted from the boot's own entropy, so it cannot collide
    /// with a device already in the pool. `from` decides whether it proves itself genuine.
    pub fn add_device(&self, from: SimFactory) -> anyhow::Result<SimDevice> {
        let mut handles = self.handles.lock().unwrap();
        self.refuse_if_handed_off()?;
        let index = handles.len();
        let (feed, on_frame) = make_frame_sink();
        let spec = SlotSpec {
            seed: self.seed.wrapping_add(index as u64),
            factory: from,
            digest: sim_firmware_bin().digest(),
            on_frame,
        };
        self.reserve_number()?;
        let router_index = self.router.add_device(spec).map_err(|e| self.slot_err(e))?;
        debug_assert_eq!(router_index, index, "pool and router device counts agree");
        self.fire_insertion_hook();
        let device = build_device(&self.router, self.allocate_number(index), index, feed);
        handles.push(device.clone());
        // Plug the new device into the tail so it powers on and enumerates to the
        // coordinator. Live because fleet mutations serialize on `handles` — but a
        // Result, not an expect: this state is externally observable, so a future
        // discipline slip should surface as an error, not a panic.
        self.router.connect(index).map_err(|e| self.slot_err(e))?;
        Ok(device)
    }

    /// Wipe every device in the fleet back to factory-blank, in place. Each keeps its
    /// number, its hardware and its place in the chain, and re-enumerates under a new id.
    ///
    /// The app is not told: this is the bench wiping the chips, not the coordinator's
    /// erase, so whatever the app recorded about the old devices stays recorded.
    pub fn erase_all_devices(&self) -> anyhow::Result<()> {
        self.router.erase_all().map_err(|e| self.slot_err(e))
    }

    /// The durable state of device `number` — seed, announced firmware digest, flash —
    /// as opaque saved-state bytes for [`add_device_from_saved_state`]. Requires the device
    /// DISCONNECTED (unplug it, then pocket it); errors on a connected or removed
    /// device. The device REMAINS in the fleet — pair with `remove_device` to model
    /// putting it in a drawer.
    pub fn save_device_state(&self, number: u32) -> anyhow::Result<Vec<u8>> {
        let index = self.index_of(number)?;
        Ok(self
            .router
            .save_device_state(index)
            .map_err(|e| self.slot_err(e))?
            .to_bytes())
    }

    /// Restore a device from [`save_device_state`] bytes as a NEW fleet member (fresh
    /// number — numbers are never reused) and plug it into the chain tail. Same seed +
    /// same flash means the SAME device identity, key shares intact; a saved state whose
    /// identity is already live in the pool is rejected (one device per identity).
    pub fn add_device_from_saved_state(&self, saved_state: Vec<u8>) -> anyhow::Result<SimDevice> {
        let decoded = frostsnap_virtual_device::DeviceSavedState::from_bytes(&saved_state)
            .map_err(|e| anyhow::anyhow!(e))?;
        let mut handles = self.handles.lock().unwrap();
        self.refuse_if_handed_off()?;
        let index = handles.len();
        let (feed, on_frame) = make_frame_sink();
        self.reserve_number()?;
        let router_index = self
            .router
            .add_device_from_saved_state(decoded, on_frame)
            .map_err(|e| self.slot_err(e))?;
        debug_assert_eq!(router_index, index, "pool and router device counts agree");
        self.fire_insertion_hook();
        let device = build_device(
            &self.router,
            self.allocate_number(router_index),
            router_index,
            feed,
        );
        handles.push(device.clone());
        self.router
            .connect(router_index)
            .map_err(|e| self.slot_err(e))?;
        Ok(device)
    }

    /// Hand the whole fleet to this app's replacement, as opaque bytes for
    /// [`restore_fleet`](Self::restore_fleet): every device's durable state and the chain
    /// they were in. The devices leave THIS pool in the same step, and it takes no more
    /// changes — every later mutation errors.
    ///
    /// That is the point of doing it here rather than a device at a time from outside.
    /// The tray and the driver keep writing to the fleet until the process is killed; a
    /// change acknowledged after its device was captured would be lost, and an erase
    /// would be undone. Here a racing change either lands first and is carried, or is
    /// refused.
    pub fn pocket_fleet(&self) -> anyhow::Result<Vec<u8>> {
        let _handles = self.handles.lock().unwrap();
        let fleet = self.router.pocket_fleet().map_err(|e| self.slot_err(e))?;
        Ok(frostsnap_virtual_device::FleetSavedState {
            devices: fleet
                .devices
                .into_iter()
                .map(|(index, saved)| (self.number_of(index), saved))
                .collect(),
            chain: fleet
                .chain
                .into_iter()
                .map(|index| self.number_of(index))
                .collect(),
        }
        .to_bytes())
    }

    /// Take in a fleet from [`pocket_fleet`](Self::pocket_fleet): the same devices, key
    /// shares intact, each a NEW fleet member under a fresh number. Returns `(was, now)`
    /// for every one, in the order they were numbered before.
    ///
    /// They arrive together and unplugged, and only then are the ones that were chained
    /// plugged in — behind anything already plugged in here, in the order they held. So
    /// the app meets exactly the devices that were connected, and never one that was not.
    pub fn restore_fleet(&self, fleet: Vec<u8>) -> anyhow::Result<Vec<(u32, u32)>> {
        let fleet = frostsnap_virtual_device::FleetSavedState::from_bytes(&fleet)
            .map_err(|e| anyhow::anyhow!(e))?;
        let mut handles = self.handles.lock().unwrap();
        self.refuse_if_handed_off()?;
        let mut was = Vec::with_capacity(fleet.devices.len());
        let mut feeds = Vec::with_capacity(fleet.devices.len());
        let mut arriving = Vec::with_capacity(fleet.devices.len());
        for (number, saved) in fleet.devices {
            let (feed, on_frame) = make_frame_sink();
            was.push(number);
            feeds.push(feed);
            arriving.push((saved, on_frame));
        }
        let chain = fleet
            .chain
            .iter()
            .map(|number| {
                was.iter()
                    .position(|carried| carried == number)
                    .expect("decoding checked every chained device is carried")
            })
            .collect();

        // The router chains the arriving devices as it admits them, and a chain is read
        // through `numbering`. Held from before the router publishes until every arrival
        // has its number, so a reader gets the chain with all of its numbers or the chain
        // from before — never an index nothing is recorded for.
        let mut numbering = self.numbering.lock().unwrap();
        self.persist_next(numbering.next + was.len() as u32)?;
        let indices = self
            .router
            .restore_fleet(arriving, chain)
            .map_err(|e| numbering.describe(e))?;
        self.fire_insertion_hook();
        Ok(indices
            .into_iter()
            .zip(feeds)
            .zip(was)
            .map(|((index, feed), was)| {
                let now = numbering.allocate(index);
                handles.push(build_device(&self.router, now, index, feed));
                (was, now)
            })
            .collect())
    }

    /// Now, on the clock that stamps [`StampedFrame::rendered_at_micros`].
    #[frb(sync)]
    pub fn now_micros(&self) -> u64 {
        now_micros()
    }

    /// The connected chain as 1-based device numbers, in order (first = the device on the
    /// coordinator USB port). Devices not listed are disconnected.
    #[frb(sync)]
    pub fn chain(&self) -> Vec<u32> {
        self.router
            .chain()
            .iter()
            .map(|&index| self.number_of(index))
            .collect()
    }

    /// Re-cable the chain to exactly these 1-based device numbers, in order. This is the
    /// single mutation behind connect, disconnect, and reorder. Invalid input (a `0`, an
    /// out-of-range number, a REMOVED number, or a duplicate) is rejected with an error,
    /// leaving the chain unchanged.
    #[frb(sync)]
    pub fn set_chain(&self, order: Vec<u32>) -> anyhow::Result<()> {
        let indices: Vec<usize> = order
            .iter()
            .map(|&n| self.index_of(n))
            .collect::<anyhow::Result<_>>()?;
        self.router.set_chain(indices).map_err(|e| self.slot_err(e))
    }
}

impl SimDevice {
    pub(crate) fn new(
        number: u32,
        index: usize,
        feed: Arc<FrameFeed>,
        router: Arc<ChainRouter>,
    ) -> Self {
        Self {
            number,
            index,
            feed,
            router,
        }
    }

    /// Connect this device (plug it into the tail of the chain) or disconnect it. Because
    /// the chain is a daisy chain, disconnecting a device also disconnects everything
    /// downstream of it (they were reached through it) — see [`ChainRouter::disconnect`].
    /// Use [`DevicePool::set_chain`] to reorder. Drives the sim tray's per-device toggle.
    #[frb(sync)]
    pub fn set_connected(&self, connected: bool) -> anyhow::Result<()> {
        let index = self.index;
        if connected {
            self.router.connect(index)
        } else {
            self.router.disconnect(index)
        }
        .map_err(|e| self.slot_err(e))
    }

    /// Set the firmware digest this device claims (64 hex chars) — any time,
    /// connected or not; the next announce (a replug's re-handshake, or the next
    /// boot) reports it. Any digest the coordinator doesn't recognize makes the
    /// app offer the bundled sim-image upgrade, so this is how a test invalidates
    /// an EXISTING device's firmware and forces the upgrade flow on it.
    #[frb(sync)]
    pub fn set_firmware_digest(&self, digest_hex: String) -> anyhow::Result<()> {
        let digest: frostsnap_coordinator::frostsnap_comms::Sha256Digest = digest_hex
            .parse()
            .map_err(|_| anyhow::anyhow!("firmware digest must be 64 hex chars"))?;
        self.router
            .set_firmware_digest(self.index, digest)
            .map_err(|e| self.slot_err(e))
    }

    /// Whether this device is currently in the chain — a state read, so a removed
    /// device is the tombstone error, never a stale `false`.
    #[frb(sync)]
    pub fn is_connected(&self) -> anyhow::Result<bool> {
        self.router
            .is_connected(self.index())
            .map_err(|e| self.slot_err(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_firmware_validates_and_is_unsigned() {
        let fw = sim_firmware_bin();
        // Unsigned (firmware_size == total_size) so validation skips the
        // KNOWN_FIRMWARE_VERSIONS check regardless of build env.
        assert_eq!(fw.firmware_size(), fw.total_size());
        // The digest the device announces must be deterministic so it always matches
        // the coordinator's latest.
        assert_eq!(fw.digest(), sim_firmware_bin().digest());
    }

    use frostsnap_virtual_device::{ByteChannel, HostEnd, VirtualSerial};
    use std::sync::mpsc;
    use std::time::Duration;

    // The pool's fleet mutations are ONE transaction: a remove released into an add's
    // insertion window (router slot published, Dart handle not yet built) must BLOCK on
    // `handles` until the add completes — not tombstone the in-flight slot, which would
    // panic the handle build or hand back a dead device.
    #[test]
    fn remove_cannot_interleave_with_an_add_in_flight() {
        let coord = HostEnd {
            rx: ByteChannel::new(),
            tx: ByteChannel::new(),
        };
        let serial = VirtualSerial::single("sim-0", coord.clone());
        let port = serial.connection();
        let router = Arc::new(ChainRouter::new(coord, port, vec![], vec![]));
        let pool = Arc::new(DevicePool::new(7, router, vec![], None, 1).unwrap());

        let (tx, rx) = mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        *pool.insertion_hook.lock().unwrap() = Some(Arc::new(move || {
            if std::thread::current().name() == Some("adder") {
                let _ = tx.lock().unwrap().send(());
                std::thread::sleep(Duration::from_millis(80));
            }
        }));

        let adder = std::thread::Builder::new()
            .name("adder".into())
            .spawn({
                let pool = pool.clone();
                move || pool.add_device(SimFactory::Genuine)
            })
            .unwrap();

        rx.recv().unwrap();
        let remover = std::thread::Builder::new()
            .name("remover".into())
            .spawn({
                let pool = pool.clone();
                move || pool.remove_device(1)
            })
            .unwrap();

        let device = adder
            .join()
            .unwrap()
            .expect("the add must complete with a live handle");
        assert_eq!(device.number(), 1);
        // The remove then lands on the COMPLETED device — an ordered removal, not a race.
        remover
            .join()
            .unwrap()
            .expect("removal after the add must succeed");
        assert!(pool.devices().is_empty());
    }

    #[test]
    fn a_frame_is_new_once_and_stamped_when_it_rendered() {
        let (feed, on_frame) = make_frame_sink();
        assert!(feed.since(0).is_none());

        let before = now_micros();
        on_frame(2, 1, vec![7; 8]);
        let after = now_micros();
        let first = feed.since(0).expect("a rendered frame is new");
        assert!((before..=after).contains(&first.rendered_at_micros));
        assert_eq!(first.frame.data, vec![7; 8]);
        assert!(feed.since(first.seq).is_none());

        on_frame(2, 1, vec![9; 8]);
        let second = feed.since(first.seq).expect("the next frame is new");
        assert!(second.seq > first.seq);
        assert!(second.rendered_at_micros >= first.rendered_at_micros);
    }

    #[test]
    fn a_removed_device_reads_as_removed() {
        let (pool, _serial) = empty_pool("sim-removed-frames");
        let device = pool.add_device(SimFactory::Genuine).unwrap();
        pool.remove_device(device.number()).unwrap();
        assert!(matches!(device.frame_since(0), Ok(FrameRead::Removed)));
    }

    // An erase swaps the device behind a handle, not the handle: the tray and the harness
    // hold these for the session and never re-fetch them.
    #[test]
    fn an_erase_keeps_numbers_and_handles() {
        let (pool, _serial) = empty_pool("sim-erase-all");
        let first = pool.add_device(SimFactory::Genuine).unwrap();
        let second = pool.add_device(SimFactory::Genuine).unwrap();
        second.set_connected(false).unwrap();
        let ids = |devices: [&SimDevice; 2]| devices.map(|device| device.id().unwrap());
        let before = ids([&first, &second]);

        pool.erase_all_devices().unwrap();

        let numbers: Vec<u32> = pool.devices().iter().map(SimDevice::number).collect();
        assert_eq!(numbers, vec![1, 2], "an erased device keeps its number");
        assert_eq!(pool.chain(), vec![1], "and its place in the chain");
        let after = ids([&first, &second]);
        assert_ne!(after[0], before[0], "the old handle reads the new identity");
        assert_ne!(after[1], before[1], "unplugged or not");
        assert!(first.is_connected().unwrap());
        second
            .set_connected(true)
            .expect("the old handle still drives the erased device");
        assert_eq!(pool.chain(), vec![1, 2]);
    }

    // A fleet handed to a replacement app arrives as it left: the same devices under new
    // numbers, the same chain, and a device that was in a drawer still in one — behind
    // whatever the new app already had plugged in. The pool it left takes no more changes.
    #[test]
    fn a_handed_off_fleet_arrives_as_it_left() {
        let dir = std::env::temp_dir().join(format!("sim-hand-off-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let counter = dir.join("sim-next-device-number");
        let (old, _old_serial) = empty_pool_counting("sim-hand-off-old", Some(counter.clone()));
        let devices: Vec<SimDevice> = (0..3)
            .map(|_| old.add_device(SimFactory::Genuine).unwrap())
            .collect();
        let ids: Vec<String> = devices.iter().map(|d| d.id().unwrap()).collect();
        old.set_chain(vec![3, 1]).unwrap();

        let fleet = old.pocket_fleet().unwrap();
        assert!(old.devices().is_empty(), "the fleet has left");
        let unplugged = frostsnap_virtual_device::DeviceSavedState::from_bytes(
            &frostsnap_virtual_device::FleetSavedState::from_bytes(&fleet)
                .unwrap()
                .devices[1]
                .1
                .to_bytes(),
        )
        .unwrap()
        .to_bytes();
        for refused in [
            old.add_device(SimFactory::Genuine).map(drop),
            old.add_device_from_saved_state(unplugged).map(drop),
            old.restore_fleet(fleet.clone()).map(drop),
            old.erase_all_devices(),
            old.set_chain(vec![]),
            old.pocket_fleet().map(drop),
        ] {
            let refused = refused.unwrap_err().to_string();
            assert!(refused.contains("handed off"), "{refused}");
        }
        assert_eq!(
            std::fs::read_to_string(&counter).unwrap(),
            "4",
            "a refused arrival must not move the number the replacement is launched with"
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            devices[0].set_connected(true).unwrap_err().to_string(),
            "device 1 was removed",
            "a handle to a carried device no longer drives anything here"
        );

        let (new, _new_serial) = empty_pool_from("sim-hand-off-new", 4);
        let already = new.add_device(SimFactory::Genuine).unwrap();
        assert_eq!(already.number(), 4);
        assert_eq!(
            new.restore_fleet(fleet).unwrap(),
            vec![(1, 5), (2, 6), (3, 7)],
            "every device, renumbered in the order it was numbered"
        );
        assert_eq!(
            new.chain(),
            vec![4, 7, 5],
            "the carried chain in its order, behind the device already plugged in"
        );
        let arrived = new.devices();
        for (was, id) in ids.iter().enumerate() {
            assert_eq!(
                &arrived[was + 1].id().unwrap(),
                id,
                "device {} arrives as itself",
                was + 1
            );
        }
        assert!(
            !arrived[2].is_connected().unwrap(),
            "the drawer device is still unplugged"
        );
    }

    // The router chains the arriving devices in the step that admits them, before the pool
    // has numbered them. The tray reads the chain on every rebuild, without the fleet lock,
    // and maps it through those numbers: a read landing in between has to wait for them
    // rather than index past the end.
    #[test]
    fn a_chain_read_during_a_restore_waits_for_its_numbers() {
        let (old, _old_serial) = empty_pool("sim-restore-read-old");
        old.add_device(SimFactory::Genuine).unwrap();
        old.add_device(SimFactory::Genuine).unwrap();
        let fleet = old.pocket_fleet().unwrap();

        let (new, _new_serial) = empty_pool_from("sim-restore-read-new", 3);
        let (tx, rx) = mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        *new.insertion_hook.lock().unwrap() = Some(Arc::new(move || {
            if std::thread::current().name() == Some("restorer") {
                tx.lock().unwrap().send(()).unwrap();
                std::thread::sleep(Duration::from_millis(80));
            }
        }));
        let restorer = std::thread::Builder::new()
            .name("restorer".into())
            .spawn({
                let new = new.clone();
                move || new.restore_fleet(fleet)
            })
            .unwrap();
        rx.recv().unwrap();
        let reader = std::thread::Builder::new()
            .name("reader".into())
            .spawn({
                let new = new.clone();
                move || new.chain()
            })
            .unwrap();

        assert_eq!(restorer.join().unwrap().unwrap(), vec![(1, 3), (2, 4)]);
        assert_eq!(
            reader.join().expect("the read must not panic"),
            vec![3, 4],
            "a chain read in the gap sees the chain with its numbers"
        );
    }

    // An add the pool has already published is acknowledged the moment it returns, so a
    // hand-off released into its insertion window must WAIT and carry the device. Capturing
    // the fleet without it would lose a device its caller was told exists.
    #[test]
    fn a_hand_off_carries_an_add_that_was_in_flight() {
        let (pool, _serial) = empty_pool("sim-hand-off-race");
        let (tx, rx) = mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        *pool.insertion_hook.lock().unwrap() = Some(Arc::new(move || {
            if std::thread::current().name() == Some("adder") {
                tx.lock().unwrap().send(()).unwrap();
                std::thread::sleep(Duration::from_millis(80));
            }
        }));
        let adder = std::thread::Builder::new()
            .name("adder".into())
            .spawn({
                let pool = pool.clone();
                move || pool.add_device(SimFactory::Genuine).map(|d| d.number())
            })
            .unwrap();
        rx.recv().unwrap();
        let hand_off = std::thread::Builder::new()
            .name("hand-off".into())
            .spawn({
                let pool = pool.clone();
                move || pool.pocket_fleet()
            })
            .unwrap();

        assert_eq!(
            adder
                .join()
                .unwrap()
                .expect("the add was already in flight"),
            1
        );
        let fleet = hand_off.join().unwrap().unwrap();
        let (new, _new_serial) = empty_pool_from("sim-hand-off-race-new", 2);
        assert_eq!(
            new.restore_fleet(fleet).unwrap(),
            vec![(1, 2)],
            "the device the add acknowledged is in what was handed over"
        );
        assert_eq!(new.chain(), vec![2], "plugged in, as the add left it");
    }

    // A relaunched app continues its session's numbering from its FIRST device. Numbering
    // from 1 and correcting afterwards cannot work: a device added in between already has
    // a number the session used before.
    #[test]
    fn a_pool_numbers_from_where_its_launcher_says() {
        let dir = std::env::temp_dir().join(format!("sim-first-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sim-next-device-number");
        let coord = HostEnd {
            rx: ByteChannel::new(),
            tx: ByteChannel::new(),
        };
        let serial = VirtualSerial::single("sim-first", coord.clone());
        let router = Arc::new(ChainRouter::new(coord, serial.connection(), vec![], vec![]));
        let pool = DevicePool::new(7, router, vec![], Some(file.clone()), 5).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "5");
        assert_eq!(pool.add_device(SimFactory::Genuine).unwrap().number(), 5);
        assert_eq!(pool.chain(), vec![5]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "6");
        assert_eq!(
            pool.remove_device(4).unwrap_err().to_string(),
            "no device 4 in this app generation"
        );
        std::fs::remove_dir_all(&dir).unwrap();

        let coord = HostEnd {
            rx: ByteChannel::new(),
            tx: ByteChannel::new(),
        };
        let serial = VirtualSerial::single("sim-first-zero", coord.clone());
        let router = Arc::new(ChainRouter::new(coord, serial.connection(), vec![], vec![]));
        let Err(zero) = DevicePool::new(7, router, vec![], None, 0) else {
            panic!("numbers are 1-based");
        };
        assert!(zero.to_string().contains("1-based"), "{zero}");
    }

    fn empty_pool(name: &str) -> (Arc<DevicePool>, VirtualSerial) {
        empty_pool_counting(name, None)
    }

    fn empty_pool_counting(
        name: &str,
        counter_file: Option<PathBuf>,
    ) -> (Arc<DevicePool>, VirtualSerial) {
        build_empty_pool(name, counter_file, 1)
    }

    fn empty_pool_from(name: &str, first_number: u32) -> (Arc<DevicePool>, VirtualSerial) {
        build_empty_pool(name, None, first_number)
    }

    fn build_empty_pool(
        name: &str,
        counter_file: Option<PathBuf>,
        first_number: u32,
    ) -> (Arc<DevicePool>, VirtualSerial) {
        let coord = HostEnd {
            rx: ByteChannel::new(),
            tx: ByteChannel::new(),
        };
        let serial = VirtualSerial::single(name, coord.clone());
        let port = serial.connection();
        let router = Arc::new(ChainRouter::new(coord, port, vec![], vec![]));
        (
            Arc::new(DevicePool::new(7, router, vec![], counter_file, first_number).unwrap()),
            serial,
        )
    }

    // restartApp reads the session's next number from this file after the old generation has
    // exited, so it must mirror every allocation. A pool starts it afresh even over an
    // existing file: on Android the app dir outlives the session that wrote it, and a stale
    // number from an earlier session would let a restart reuse numbers this one has handed out.
    #[test]
    fn the_counter_file_mirrors_the_pool() {
        let dir = std::env::temp_dir().join(format!("sim-counter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sim-next-device-number");
        std::fs::write(&file, "9").unwrap();
        let read = || std::fs::read_to_string(&file).unwrap();

        let (pool, _s) = empty_pool_counting("sim-counter-0", Some(file.clone()));
        assert_eq!(read(), "1", "a new pool ignores a stale file");
        pool.add_device(SimFactory::Genuine).unwrap();
        pool.add_device(SimFactory::Genuine).unwrap();
        assert_eq!(read(), "3", "every allocation is recorded");
        let fleet = pool.pocket_fleet().unwrap();
        let (new, _n) = empty_pool_counting("sim-counter-new", Some(file.clone()));
        new.restore_fleet(fleet).unwrap();
        assert_eq!(
            read(),
            "3",
            "a restored fleet's numbers are recorded together"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    // The file must never trail a number already handed out, or a restart could hand it out again.
    #[test]
    fn a_counter_that_cannot_be_recorded_fails_the_add() {
        let dir = std::env::temp_dir().join(format!("sim-counter-ro-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sim-next-device-number");
        let (pool, _s) = empty_pool_counting("sim-counter-1", Some(file.clone()));
        std::fs::remove_dir_all(&dir).unwrap();
        let Err(err) = pool.add_device(SimFactory::Genuine) else {
            panic!("an add whose number cannot be recorded must fail");
        };
        let err = format!("{err:#}");
        assert!(
            err.contains("could not record the next device number"),
            "{err}"
        );
    }
}
