//! One usbfs completion queue serves both endpoints. Only the forwarding
//! thread submits or reaps requests. No borrowed buffer escapes a public call.
use super::{Format, Link, USB, Usb, Usb3Speed, ioctl};
use std::{
    cell::UnsafeCell,
    io,
    os::fd::AsRawFd,
    ptr,
    time::{Duration, Instant},
};

// At 16 KiB per block this covers about 3 ms of USB 2 traffic per direction.
pub const DEPTH: usize = 8;
const USB2_MAX_DEPTH: usize = 16;
// A large negotiated block already has plenty of data queued at depth eight.
// Limit extra buffering on USB 2 to avoid queuing a long burst behind a write.
const USB2_BURST_BYTES: usize = 192 * 1024;

// Keep the normal queue for discovery and short transfers. Increase it only
// for sustained traffic. Separate high/low thresholds avoid flapping when
// the rate fluctuates, and slow writes take priority over throughput.
struct Demand {
    since: Instant,
    received: u64,
    sent: u64,
    depth: usize,
    limit: usize,
    super_blocks: Option<(usize, usize)>,
}

impl Demand {
    fn new(link: Link, rx_size: usize, tx_size: usize) -> Self {
        // Bound both directions together to under 4 MiB even at 20 Gbps.
        // These are ceilings. The observed load determines the actual depth.
        let limit = match link {
            Link::Default => DEPTH,
            Link::Usb2 => (USB2_BURST_BYTES / rx_size.max(tx_size)).clamp(DEPTH, USB2_MAX_DEPTH),
            Link::Usb3(Usb3Speed::Gbps5) => 16,
            Link::Usb3(Usb3Speed::Gbps10) => 24,
            Link::Usb3(Usb3Speed::Gbps20) => 32,
        };
        Self {
            since: Instant::now(),
            received: 0,
            sent: 0,
            depth: DEPTH,
            limit,
            super_blocks: matches!(link, Link::Usb3(_)).then_some((rx_size, tx_size)),
        }
    }

    fn sample(&mut self, now: Instant, received: u64, sent: u64, congested: bool) {
        let elapsed = now.duration_since(self.since);
        if elapsed < Duration::from_millis(40) {
            return;
        }
        let rx = received.saturating_sub(self.received);
        let tx = sent.saturating_sub(self.sent);
        self.since = now;
        self.received = received;
        self.sent = sent;
        let ms = elapsed.as_millis() as u64;
        let kib_per_ms = rx.saturating_add(tx) / 1024 / ms;
        if congested || kib_per_ms < 4 {
            self.depth = self.depth.saturating_sub(4).max(DEPTH);
        } else if let Some((rx_size, tx_size)) = self.super_blocks {
            // The device can accept different block sizes in each direction.
            // Size the common queue for 3 ms of the busier endpoint. Grow
            // gradually so a slow disk doesn't build a needless backlog.
            let blocks =
                |bytes: u64, size: usize| (bytes / ms).saturating_mul(3).div_ceil(size as u64);
            let target = blocks(rx, rx_size)
                .max(blocks(tx, tx_size))
                .min(self.limit as u64) as usize;
            let target = target.next_multiple_of(4).clamp(DEPTH, self.limit);
            self.depth = target.clamp(self.depth.saturating_sub(4), self.depth + 4);
        } else if kib_per_ms >= 12 {
            self.depth = (self.depth + 4).min(self.limit);
        }
    }
}

// linux/usbdevice_fs.h, struct usbdevfs_urb without the trailing ISO array.
#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: i32,
    flags: u32,
    buffer: *mut u8,
    buffer_length: i32,
    actual_length: i32,
    start_frame: i32,
    stream_id: u32,
    error_count: i32,
    signr: u32,
    usercontext: *mut libc::c_void,
}

struct Slot {
    urb: UnsafeCell<Urb>,
    data: Box<[u8]>,
    submitted: Option<Instant>,
}

impl Slot {
    fn new(endpoint: u8, capacity: usize) -> Self {
        Self {
            urb: UnsafeCell::new(Urb {
                kind: 3, // USBDEVFS_URB_TYPE_BULK
                endpoint,
                status: 0,
                flags: 0,
                buffer: ptr::null_mut(),
                buffer_length: 0,
                actual_length: 0,
                start_frame: 0,
                stream_id: 0,
                error_count: 0,
                signr: 0,
                usercontext: ptr::null_mut(),
            }),
            data: vec![0; capacity].into_boxed_slice(),
            submitted: None,
        }
    }

    fn submit(&mut self, usb: &Usb, len: usize) -> io::Result<()> {
        assert!(self.submitted.is_none() && (1..=self.data.len()).contains(&len));
        let urb = self.urb.get_mut();
        urb.buffer = self.data.as_mut_ptr();
        urb.buffer_length = len as i32;
        urb.actual_length = 0;
        urb.status = 0;
        // SAFETY: the URB and data have fixed addresses in the queue. From
        // submission until REAPURBNDELAY or close, neither is reused or freed.
        let result = unsafe {
            libc::ioctl(
                usb.file.as_raw_fd(),
                libc::_IOR::<Urb>(USB, 10),
                self.urb.get(),
            )
        };
        if result < 0 {
            return usb.track(Err(io::Error::last_os_error())).map(|_| ());
        }
        self.submitted = Some(Instant::now());
        Ok(())
    }

    fn finish(&mut self) -> io::Result<usize> {
        if self.submitted.take().is_none() {
            return Err(io::Error::other("Unexpected USB completion"));
        }
        let urb = self.urb.get_mut();
        if urb.status < 0 {
            return Err(io::Error::from_raw_os_error(-urb.status));
        }
        if urb.status != 0 || !(0..=urb.buffer_length).contains(&urb.actual_length) {
            return Err(io::Error::other("Invalid USB completion"));
        }
        if urb.endpoint & 0x80 == 0 && urb.actual_length != urb.buffer_length {
            // A partial NTB might already have delivered several frames.
            return Err(io::Error::new(io::ErrorKind::WriteZero, "Short NCM write"));
        }
        Ok(urb.actual_length as usize)
    }
}

pub struct Queue {
    // Drop order matters. usbfs cancels outstanding requests on close, even
    // after a failed discard. Close our sole handle before freeing the slots.
    usb: Usb,
    slots: Box<[Slot]>,
    demand: Demand,
}

impl Queue {
    pub fn new(usb: Usb, format: &Format, link: Link) -> Self {
        let ep = usb.control / 2 + 1;
        let demand = Demand::new(link, format.rx_size, format.tx_size);
        let slots = (0..2 * demand.limit)
            .map(|i| {
                if i < demand.limit {
                    Slot::new(ep | 0x80, format.rx_size)
                } else {
                    Slot::new(ep, format.tx_size)
                }
            })
            .collect();
        Self { usb, slots, demand }
    }

    pub fn fd(&self) -> libc::c_int {
        self.usb.file.as_raw_fd()
    }

    pub fn disconnected(&mut self) -> io::Error {
        // poll can report removal before any request returns ENODEV. Leave
        // cleanup to close in either case, without issuing more device calls.
        *self.usb.active.get_mut() = false;
        io::Error::from_raw_os_error(libc::ENODEV)
    }

    /// Fall back only before the first submission. A mid-stream failure must
    /// end this session, never replay data through another path.
    pub fn start(&mut self) -> io::Result<Option<&Usb>> {
        for (i, slot) in self.slots[..DEPTH].iter_mut().enumerate() {
            match slot.submit(&self.usb, slot.data.len()) {
                Err(e)
                    if i == 0
                        && matches!(
                            e.raw_os_error(),
                            Some(libc::ENOTTY | libc::ENOSYS | libc::EOPNOTSUPP | libc::EINVAL)
                        ) =>
                {
                    return Ok(Some(&self.usb));
                }
                result => result?,
            }
        }
        Ok(None)
    }

    pub fn can_send(&self) -> bool {
        self.slots[self.slots.len() / 2..][..self.demand.depth]
            .iter()
            .any(|s| s.submitted.is_none())
    }

    pub fn send(&mut self, mut fill: impl FnMut(&mut [u8]) -> io::Result<usize>) -> io::Result<()> {
        let base = self.slots.len() / 2;
        for slot in &mut self.slots[base..base + self.demand.depth] {
            if slot.submitted.is_some() {
                continue;
            }
            let len = fill(&mut slot.data)?;
            if len == 0 {
                break;
            }
            slot.submit(&self.usb, len)?;
        }
        Ok(())
    }

    pub fn depth(&self) -> usize {
        self.demand.depth
    }

    pub fn maintain(&mut self, received: u64, sent: u64) -> io::Result<()> {
        let now = Instant::now();
        let mut congested = false;
        let base = self.slots.len() / 2;
        // Include every in-flight write even after lowering the target.
        for submitted in self.slots[base..].iter().filter_map(|s| s.submitted) {
            let age = now.duration_since(submitted);
            if age >= Duration::from_secs(2) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "USB transmit stalled",
                ));
            }
            congested |= age >= Duration::from_millis(32);
        }
        let old = self.demand.depth;
        self.demand.sample(now, received, sent, congested);
        // Retire excess reads only when they complete. Discarding a pending
        // read on a live link could lose part of the byte stream.
        for i in old..self.demand.depth {
            let slot = &mut self.slots[i];
            if slot.submitted.is_none()
                && let Err(error) = slot.submit(&self.usb, slot.data.len())
            {
                if !matches!(
                    error.raw_os_error(),
                    Some(libc::ENOMEM | libc::ENOSPC | libc::EAGAIN)
                ) {
                    return Err(error);
                }
                self.demand.depth = DEPTH;
                self.demand.limit = DEPTH;
                break;
            }
        }
        Ok(())
    }

    /// A successful completion either frees a transmit slot or hands one
    /// validated receive length to the decoder before resubmitting the read.
    pub fn complete(
        &mut self,
        sent: &mut u64,
        receive: impl FnOnce(&[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        let mut done: *mut Urb = ptr::null_mut();
        match self.usb.track(ioctl(
            &self.usb.file,
            libc::_IOW::<*mut Urb>(USB, 13),
            &mut done,
        )) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            result => result?,
        };
        // Never dereference an address returned by the kernel directly.
        let index = self
            .slots
            .iter()
            .position(|s| s.urb.get() == done)
            .ok_or_else(|| io::Error::other("Unknown USB request"))?;
        let receive_slot = index < self.slots.len() / 2;
        let slot = &mut self.slots[index];
        let len = self.usb.track(slot.finish())?;
        if receive_slot {
            if len > 0 {
                receive(&slot.data[..len])?;
            }
            if index < self.demand.depth {
                slot.submit(&self.usb, slot.data.len())?;
            }
        } else {
            *sent += len as u64;
        }
        Ok(true)
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        if !*self.usb.active.get_mut() {
            return;
        }
        for slot in &self.slots {
            if slot.submitted.is_some() {
                // SAFETY: USBDEVFS_DISCARDURB takes the original URB address.
                // A completion racing cancellation can already be off the
                // pending list. Final cleanup belongs to the file close.
                unsafe { libc::ioctl(self.fd(), libc::_IO(USB, 11), slot.urb.get()) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, sync::atomic::AtomicBool};

    #[test]
    fn queue_grows_only_for_sustained_load_and_backs_off_on_congestion_or_idle() {
        for adaptive in [true, false] {
            let mut demand = Demand::new(
                if adaptive { Link::Usb2 } else { Link::Default },
                8192,
                8192,
            );
            let start = demand.since;
            let mut bytes = 0;
            for (ms, kib, slow, target) in [
                (10, 256, false, 8),
                (40, 512, false, 12),
                (80, 1024, false, 16),
                (120, 1024, false, 16),
                (160, 256, false, 16),
                (200, 1024, true, 12),
                (400, 0, false, 8),
                (600, 0, false, 8),
            ] {
                bytes += kib * 1024;
                demand.sample(start + Duration::from_millis(ms), bytes, 0, slow);
                assert_eq!(demand.depth, if adaptive { target } else { DEPTH });
            }
        }
    }

    #[test]
    fn sustained_queue_is_capped_by_negotiated_block_size() {
        for (kib, limit) in [(8, 16), (16, 12), (32, 8)] {
            let mut demand = Demand::new(Link::Usb2, kib * 1024, kib * 1024);
            let start = demand.since;
            for n in 1..=4 {
                demand.sample(start + Duration::from_millis(40 * n), 0, n << 20, false);
            }
            assert_eq!(demand.depth, limit);
            demand.sample(start + Duration::from_millis(200), 0, 5 << 20, true);
            assert_eq!(demand.depth, DEPTH.max(limit - 4));
        }
    }

    #[test]
    fn asymmetric_superspeed_links_use_the_active_endpoint_size() {
        let small = 16 * 1024;
        let large = 63 * 1024;
        let traffic = 4 << 20;
        for (rx, tx, received, sent, depth) in [
            (small, large, traffic, 0, 12),
            (small, large, 0, traffic, 8),
            (large, small, traffic, 0, 8),
            (large, small, 0, traffic, 12),
            (large, large, traffic, traffic, 8),
        ] {
            let mut demand = Demand::new(Link::Usb3(Usb3Speed::Gbps10), rx, tx);
            demand.sample(
                demand.since + Duration::from_millis(40),
                received,
                sent,
                false,
            );
            assert_eq!(demand.depth, depth);
        }
        assert_eq!(Demand::new(Link::Usb2, small, 32 * 1024).limit, DEPTH);
    }

    #[test]
    fn superspeed_ceiling_depends_on_rate_and_depth_tracks_actual_load() {
        for (rate, limit) in [
            (Usb3Speed::Gbps5, 16),
            (Usb3Speed::Gbps10, 24),
            (Usb3Speed::Gbps20, 32),
        ] {
            let mut demand = Demand::new(Link::Usb3(rate), 63 * 1024, 63 * 1024);
            let start = demand.since;
            demand.sample(start + Duration::from_millis(40), 1024 * 1024, 0, false);
            assert_eq!(demand.depth, DEPTH);
            for n in 1..=7 {
                let previous = demand.depth;
                demand.sample(
                    start + Duration::from_millis(40 + 40 * n),
                    n << 25,
                    0,
                    false,
                );
                assert_eq!(demand.depth, limit.min(previous + 4));
            }
            assert_eq!(demand.depth, limit);
            demand.sample(start + Duration::from_millis(360), 8 << 25, 0, true);
            assert_eq!(demand.depth, limit - 4);
            for n in 1..=6 {
                demand.sample(
                    start + Duration::from_millis(360 + n * 50),
                    8 << 25,
                    0,
                    false,
                );
            }
            assert_eq!(demand.depth, DEPTH);
        }
    }

    #[test]
    fn only_exact_writes_and_bounded_reads_complete_once() {
        for (endpoint, len, status, ok) in [
            (1, 1024, 0, true),
            (1, 1023, 0, false),
            (1, 0, 0, false),
            (0x81, 0, 0, true),
            (0x81, 1023, 0, true),
            (0x81, -1, 0, false),
            (0x81, 1025, 0, false),
            (0x81, 128, -libc::ENODEV, false),
            (1, 1024, -libc::EIO, false),
        ] {
            let mut slot = Slot::new(endpoint, 1024);
            slot.submitted = Some(Instant::now());
            let urb = slot.urb.get_mut();
            urb.buffer_length = 1024;
            urb.actual_length = len;
            urb.status = status;
            let result = slot.finish();
            assert_eq!(result.is_ok(), ok);
            if status != 0 {
                assert_eq!(result.unwrap_err().raw_os_error(), Some(-status));
            }
            assert!(slot.finish().is_err());
        }
    }

    #[test]
    fn unsupported_usbfs_falls_back_before_io_and_busy_slots_are_not_reused() {
        let usb = Usb {
            file: File::open("/dev/null").unwrap(),
            control: 2,
            active: AtomicBool::new(false),
        };
        let format = Format::parse(&[
            28, 0, 1, 0, 0, 64, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0, 0, 128, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0,
        ])
        .unwrap();
        let mut q = Queue::new(usb, &format, Link::Usb2);
        assert!(q.start().unwrap().is_some());
        assert!(q.slots.iter().all(|s| s.submitted.is_none()));
        assert!(q.can_send());
        let old = Instant::now() - Duration::from_secs(3);
        let base = q.slots.len() / 2;
        for (i, s) in q.slots.iter_mut().enumerate() {
            assert_eq!(s.urb.get_mut().endpoint, if i < base { 0x82 } else { 2 });
            assert_eq!(s.data.len(), if i < base { 16384 } else { 32768 });
            s.submitted = Some(if i < base { old } else { Instant::now() });
        }
        assert!(!q.can_send());
        q.send(|_| panic!("overwrote a submitted buffer")).unwrap();
        q.maintain(0, 0).unwrap(); // idle reads have no deadline
        q.slots[2 * base - 1].submitted = Some(old);
        assert_eq!(
            q.maintain(0, 0).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
