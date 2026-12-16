//! Independent allocation ceiling for discovery ingress (`soundness/drift_guard`).
//!
//! A separate test binary with its own counting global allocator, so the
//! instrumentation never reaches a production build. Only allocations made by the
//! measuring thread while a measurement is open are counted, which keeps the numbers
//! independent of whatever the test harness does on other threads.
//!
//! The production decoder is exercised exactly as `UdpFramed` drives it: one reusable
//! 64 KiB receive buffer refilled per datagram.

#![forbid(unsafe_op_in_unsafe_fn)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use bytes::BytesMut;
use ethrex_p2p::discovery::{
    MAX_DISCOVERY_PACKET_SIZE,
    codec::{DiscriminatingCodec, IngressDatagram, MAX_BUFFERED_DISCOVERY_PACKETS},
};

/// Peak incremental heap the codec, its receive buffer and the retained frames may use.
const CEILING_BYTES: usize = 512 * 1024;
/// Receive buffer size `UdpFramed` reserves.
const RECEIVE_BUFFER_BYTES: usize = 64 * 1024;

struct CountingAllocator;

// Per-thread counters: tests measuring concurrently on different threads never mix.
thread_local! {
    static MEASURING: Cell<bool> = const { Cell::new(false) };
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn measuring() -> bool {
    MEASURING.try_with(Cell::get).unwrap_or(false)
}

fn record_alloc(size: usize) {
    let size = isize::try_from(size).unwrap_or(isize::MAX);
    let _ = LIVE.try_with(|live| {
        let now = live.get().saturating_add(size);
        live.set(now);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(now)));
    });
    let _ = ALLOCATIONS.try_with(|count| count.set(count.get().saturating_add(1)));
}

fn record_dealloc(size: usize) {
    let size = isize::try_from(size).unwrap_or(isize::MAX);
    let _ = LIVE.try_with(|live| live.set(live.get().saturating_sub(size)));
}

// SAFETY: every call is forwarded unchanged to the system allocator; the counters are
// side bookkeeping that never touches the returned memory.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && measuring() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if measuring() {
            record_dealloc(layout.size());
        }
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() && measuring() {
            record_dealloc(layout.size());
            record_alloc(new_size);
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Heap accounting for one measured section on the current thread.
struct Measurement;

impl Measurement {
    fn start() -> Self {
        LIVE.with(|live| live.set(0));
        PEAK.with(|peak| peak.set(0));
        ALLOCATIONS.with(|count| count.set(0));
        MEASURING.with(|m| m.set(true));
        Measurement
    }

    fn live(&self) -> isize {
        LIVE.with(Cell::get)
    }

    fn peak(&self) -> isize {
        PEAK.with(Cell::get)
    }

    fn allocations(&self) -> usize {
        ALLOCATIONS.with(Cell::get)
    }
}

impl Drop for Measurement {
    fn drop(&mut self) {
        MEASURING.with(|m| m.set(false));
    }
}

static FRAME: [u8; MAX_DISCOVERY_PACKET_SIZE] = [0xa5; MAX_DISCOVERY_PACKET_SIZE];

/// Loads one maximum-sized datagram into the receive buffer, as a socket read does.
fn receive(buffer: &mut BytesMut) {
    buffer.clear();
    buffer.extend_from_slice(&FRAME);
}

fn ceiling() -> isize {
    isize::try_from(CEILING_BYTES).unwrap_or(isize::MAX)
}

#[test]
fn holding_the_full_budget_of_maximum_frames_stays_below_the_ceiling() {
    // Fixture storage is allocated before measuring, so only the codec path counts.
    let mut retained: Vec<IngressDatagram> = Vec::with_capacity(MAX_BUFFERED_DISCOVERY_PACKETS);

    let measurement = Measurement::start();
    let mut codec = DiscriminatingCodec::new();
    let mut buffer = BytesMut::with_capacity(RECEIVE_BUFFER_BYTES);
    for _ in 0..MAX_BUFFERED_DISCOVERY_PACKETS {
        receive(&mut buffer);
        retained.push(
            codec.decode_datagram(&mut buffer).unwrap_or_else(|| {
                panic!("a maximum-sized datagram within budget must be admitted")
            }),
        );
    }
    let peak = measurement.peak();
    assert!(
        peak < ceiling(),
        "holding {} frames of {} bytes peaked at {peak} bytes, ceiling {CEILING_BYTES}",
        MAX_BUFFERED_DISCOVERY_PACKETS,
        MAX_DISCOVERY_PACKET_SIZE
    );
    eprintln!(
        "discovery ingress: {MAX_BUFFERED_DISCOVERY_PACKETS} frames of \
         {MAX_DISCOVERY_PACKET_SIZE} bytes peaked at {peak} heap bytes \
         across {} allocations (ceiling {CEILING_BYTES})",
        measurement.allocations()
    );
    let payload_bytes = MAX_BUFFERED_DISCOVERY_PACKETS * MAX_DISCOVERY_PACKET_SIZE;
    assert!(
        peak >= isize::try_from(payload_bytes).unwrap_or(isize::MAX),
        "the measurement must account for every retained payload (peak {peak})"
    );
    assert_eq!(retained.len(), MAX_BUFFERED_DISCOVERY_PACKETS);
    assert!(
        retained
            .iter()
            .all(|d| d.data().as_ref() == FRAME.as_slice())
    );
    drop(measurement);
}

#[test]
fn saturated_input_allocates_nothing_and_release_restores_capacity() {
    let mut retained: Vec<IngressDatagram> = Vec::with_capacity(MAX_BUFFERED_DISCOVERY_PACKETS);
    let mut codec = DiscriminatingCodec::new();
    let mut buffer = BytesMut::with_capacity(RECEIVE_BUFFER_BYTES);
    for _ in 0..MAX_BUFFERED_DISCOVERY_PACKETS {
        receive(&mut buffer);
        retained.extend(codec.decode_datagram(&mut buffer));
    }
    assert_eq!(codec.available_permits(), 0);

    // Sustained input against a saturated codec: nothing admitted, nothing allocated,
    // whatever the volume.
    let measurement = Measurement::start();
    for _ in 0..100_000 {
        receive(&mut buffer);
        assert!(codec.decode_datagram(&mut buffer).is_none());
    }
    assert_eq!(
        measurement.allocations(),
        0,
        "a dropped datagram must not allocate"
    );
    assert_eq!(
        measurement.live(),
        0,
        "saturated input must not grow the heap"
    );
    assert_eq!(retained.len(), MAX_BUFFERED_DISCOVERY_PACKETS);

    // Releasing the frames frees their payloads and every permit.
    retained.clear();
    let released = -measurement.live();
    let payload_bytes = isize::try_from(MAX_BUFFERED_DISCOVERY_PACKETS * MAX_DISCOVERY_PACKET_SIZE)
        .unwrap_or(isize::MAX);
    assert!(
        released >= payload_bytes,
        "dropping the frames must release their payloads (released {released})"
    );
    assert_eq!(codec.available_permits(), MAX_BUFFERED_DISCOVERY_PACKETS);
    drop(measurement);

    receive(&mut buffer);
    assert!(
        codec.decode_datagram(&mut buffer).is_some(),
        "admission resumes once capacity returns"
    );
}
