//! File bytes only. Offers, checkpoints, digests and receipts retain their
//! existing framing. Both the wire and disk stages operate on bounded buffers.
use super::{CHUNK, delta};
use crate::network::Usb3Speed;
use anyhow::{Context, Result};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use ring::digest;
use std::io::{self, BufWriter, Read, Seek, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

// The negotiated deflate_1m format restarts at every file or accepted offset.
// Each 1 MiB chunk (including the shorter tail) of at least MIN_BLOCK has a
// big-endian u32 stored length: zero = raw, otherwise one zlib stream.
// Smaller tails have no prefix. Never share a dictionary across chunks.
const _: () = assert!(CHUNK == 1024 * 1024);
pub(super) const MIN_BLOCK: usize = 4096;
const SAMPLE: usize = 8192;
const PIPELINE_MIN: u64 = 4 * CHUNK as u64;
const LOCAL_INTERVAL: u64 = 64 * CHUNK as u64;

// Long runs of matching blocks can leave TLS idle for longer than the
// socket timeout on a slow disk. Both peers exchange the cumulative number
// of locally reconstructed bytes every 64 MiB. This also bounds how far the
// faster side can get ahead. Entirely skipped copies have no payload phase.
fn local_boundary(total: &mut u64, bytes: usize) -> bool {
    let previous = *total / LOCAL_INTERVAL;
    *total += bytes as u64;
    *total / LOCAL_INTERVAL != previous
}

fn synchronize(wire: &mut (impl Read + Write), bytes: u64) -> io::Result<()> {
    wire.write_all(&bytes.to_be_bytes())?;
    wire.flush()?;
    let mut peer = [0; 8];
    wire.read_exact(&mut peer)?;
    if u64::from_be_bytes(peer) != bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Block reuse offset mismatch",
        ));
    }
    Ok(())
}

// Reuse the largest range seen so far. Shrinking and growing this buffer for
// each file would repeatedly zero memory immediately before overwriting it.
fn workspace(scratch: &mut Vec<u8>, len: usize) -> &mut [u8] {
    if scratch.len() < len {
        scratch.resize(len, 0);
    }
    &mut scratch[..len]
}

fn compress(codec: &mut Compress, data: &[u8], out: &mut [u8]) -> io::Result<usize> {
    codec.reset();
    // Give up if the saving would be less than one eighth.
    let limit = data.len() - data.len() / 8;
    let status = codec.compress(data, &mut out[..limit], FlushCompress::Finish)?;
    Ok(
        if status == Status::StreamEnd && codec.total_in() == data.len() as u64 {
            codec.total_out() as usize
        } else {
            0
        },
    )
}

fn encode(codec: &mut Compress, data: &mut [u8], scratch: &mut [u8]) -> io::Result<usize> {
    if data.len() >= 4 * SAMPLE && compress(codec, &data[..SAMPLE], scratch)? == 0 {
        return Ok(0);
    }
    let len = compress(codec, data, scratch)?;
    data[..len].copy_from_slice(&scratch[..len]);
    Ok(len)
}

// A video can have a compressible container header followed by gigabytes of
// encoded data. Back off after two misses, and occasionally probe again so a
// mixed file can switch back. The decision never depends on the extension.
#[derive(Default)]
struct Sampling {
    misses: u8,
    skip: u8,
}

impl Sampling {
    fn probe(&mut self, data: &[u8]) -> bool {
        if self.skip == 0 || data.len() < CHUNK || data[..128].is_ascii() {
            return true;
        }
        self.skip -= 1;
        false
    }

    fn record(&mut self, compressed: bool) {
        if compressed {
            *self = Self::default();
        } else {
            self.misses = (self.misses + 1).min(6);
            if self.misses >= 2 {
                self.skip = (1 << (self.misses - 1)) - 1;
            }
        }
    }
}

// On faster links saving bytes may cost more CPU time than sending them.
// Start with the negotiated line rate, then measure full raw TLS writes so a
// slower adapter or receiver can make compression worthwhile. Only the writer
// updates this estimate. The encoder needs no synchronization with file data.
struct WireCost(AtomicU64);

impl WireCost {
    fn new(rate: Usb3Speed) -> Self {
        Self(AtomicU64::new(8 * CHUNK as u64 / rate as u64))
    }

    fn micros(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn observe(&self, elapsed: Duration) {
        // Smooth short writes into socket buffers and bound isolated stalls.
        let sample = elapsed.as_micros().min(100_000) as u64;
        self.0
            .store((self.micros() * 3 + sample) / 4, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct CompressionBudget {
    break_even_us: u64,
    skip: u8,
    misses: u8,
}

impl CompressionBudget {
    fn probe(&mut self, wire: &WireCost) -> bool {
        if self.skip == 0 || wire.micros() >= self.break_even_us {
            return true;
        }
        self.skip -= 1;
        false
    }

    fn record(&mut self, wire: &WireCost, elapsed: Duration, saved: usize) {
        // The probe already paid for encoding. Use its result now, and
        // decide how long to wait before trying another full block.
        let cost = elapsed.as_micros().min(100_000) as u64;
        self.break_even_us = (cost * CHUNK as u64).div_ceil(saved as u64);
        let observed = wire.micros();
        if self.break_even_us <= observed {
            *self = Self::default();
        } else {
            self.misses = (self.misses + 1).min(5);
            self.skip = (1 << (self.misses + 1)) - 1;
            // A cold encoder can make the first probe unusually slow. Wait
            // for a second sample before extending the gap on fast links.
            if self.misses >= 2 && self.break_even_us > observed * 2 {
                self.skip = self.skip.max(31);
            }
        }
    }
}

fn decode(
    codec: &mut Decompress,
    wire: &mut impl Read,
    data: &mut [u8],
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    let mut prefix = [0; 4];
    wire.read_exact(&mut prefix)?;
    let len = u32::from_be_bytes(prefix) as usize;
    if len == 0 {
        return wire.read_exact(data);
    }
    // The approved file size determines the output allocation, never a
    // peer-supplied expansion ratio, size or end-of-stream marker.
    if len >= data.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid compressed length",
        ));
    }
    let scratch = workspace(scratch, len);
    wire.read_exact(scratch)?;
    codec.reset(true);
    let status = codec.decompress(scratch, data, FlushDecompress::Finish)?;
    if status != Status::StreamEnd
        || codec.total_in() != len as u64
        || codec.total_out() != data.len() as u64
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid compressed file block",
        ));
    }
    Ok(())
}

pub(super) struct Sender<'a, W: Write> {
    pub wire: BufWriter<&'a mut W>,
    buffer: Vec<u8>,
    reference: Vec<u8>,
    scratch: Vec<u8>,
    codec: Option<Compress>,
    wire_cost: Option<WireCost>,
    matched: u64,
}

enum Block {
    Wire(usize),
    Local,
}

impl<'a, W: Read + Write> Sender<'a, W> {
    pub fn new(
        wire: &'a mut W,
        buffer: Vec<u8>,
        compressed: bool,
        usb3_speed: Option<Usb3Speed>,
    ) -> Self {
        Self {
            // Coalesce small files and their digests into fewer TLS writes.
            wire: BufWriter::with_capacity(64 * 1024, wire),
            buffer,
            reference: Vec::new(),
            scratch: Vec::new(),
            codec: compressed.then(|| Compress::new(Compression::fast(), true)),
            wire_cost: usb3_speed.filter(|_| compressed).map(WireCost::new),
            matched: 0,
        }
    }

    pub fn file(
        &mut self,
        source: &mut (impl Read + Seek + Send),
        bytes: u64,
        verify_reads: bool,
        mut reuse: Option<(&delta::Blocks, u64)>,
        hasher: &mut digest::Context,
        copied: impl FnMut(u64) -> Result<()>,
    ) -> Result<()> {
        let compressed = self.codec.is_some();
        let codec = &mut self.codec;
        let count = bytes.min(CHUNK as u64) as usize;
        let reference = workspace(&mut self.reference, if verify_reads { count } else { 0 });
        let scratch = if compressed && count >= MIN_BLOCK {
            workspace(&mut self.scratch, count)
        } else {
            &mut []
        };
        let mut sampling = Sampling::default();
        let wire_cost = self.wire_cost.as_ref();
        let mut budget = CompressionBudget::default();
        pipeline(
            bytes,
            &mut self.buffer,
            |data| {
                if verify_reads {
                    let reference = &mut reference[..data.len()];
                    source.read_exact(reference)?;
                    source.seek_relative(-(data.len() as i64))?;
                    source.read_exact(data)?;
                    if data != reference {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Source changed between reads",
                        ));
                    }
                } else {
                    source.read_exact(data)?;
                }
                Ok(())
            },
            |data| {
                // Hash the verified, uncompressed bytes in file order.
                hasher.update(data);
                if let Some((blocks, offset)) = &mut reuse {
                    let local = blocks.contains(*offset);
                    *offset += data.len() as u64;
                    if local {
                        return Ok(Block::Local);
                    }
                }
                if let Some(codec) = codec
                    && data.len() >= MIN_BLOCK
                    && sampling.probe(data)
                    && wire_cost.is_none_or(|cost| budget.probe(cost))
                {
                    let probe = wire_cost
                        .filter(|_| data.len() == CHUNK)
                        .map(|cost| (cost, Instant::now()));
                    let len = encode(codec, data, scratch)?;
                    sampling.record(len != 0);
                    if let Some((cost, start)) = probe
                        && len != 0
                    {
                        budget.record(cost, start.elapsed(), data.len() - len);
                    }
                    return Ok(Block::Wire(len));
                }
                Ok(Block::Wire(0))
            },
            |data, block| {
                let Block::Wire(len) = block else {
                    if local_boundary(&mut self.matched, data.len()) {
                        self.wire.flush()?;
                        synchronize(self.wire.get_mut(), self.matched)?;
                    }
                    return Ok(());
                };
                if compressed && data.len() >= MIN_BLOCK {
                    self.wire.write_all(&(len as u32).to_be_bytes())?;
                }
                let sample = wire_cost
                    .filter(|_| len == 0 && data.len() == CHUNK)
                    .map(|cost| (cost, Instant::now()));
                self.wire
                    .write_all(if len == 0 { data } else { &data[..len] })?;
                if let Some((cost, start)) = sample {
                    cost.observe(start.elapsed());
                }
                Ok(())
            },
            copied,
        )
    }
}

pub(super) struct Receiver<'a, R> {
    pub wire: &'a mut R,
    pub cancelled: &'a AtomicBool,
    pub buffer: Vec<u8>,
    pub reused_bytes: u64,
    matched: u64,
    scratch: Vec<u8>,
    codec: Option<Decompress>,
}

impl<'a, R: Read + Write + Send> Receiver<'a, R> {
    pub fn new(wire: &'a mut R, compressed: bool, cancelled: &'a AtomicBool) -> Self {
        Self {
            wire,
            cancelled,
            buffer: vec![0; CHUNK],
            reused_bytes: 0,
            matched: 0,
            scratch: Vec::new(),
            codec: compressed.then(|| Decompress::new(true)),
        }
    }

    pub fn file(
        &mut self,
        output: &mut impl Write,
        bytes: u64,
        reuse: Option<(&delta::Basis, u64)>,
        hasher: &mut digest::Context,
        copied: impl FnMut(u64) -> Result<()>,
    ) -> Result<()> {
        let mut local = match reuse {
            Some((basis, offset)) => Some((basis, basis.open()?, offset)),
            None => None,
        };
        pipeline(
            bytes,
            &mut self.buffer,
            |data| {
                if let Some((basis, file, offset)) = &mut local {
                    let reused = basis.read(file, *offset, data)?;
                    *offset += data.len() as u64;
                    if reused {
                        self.reused_bytes += data.len() as u64;
                        if !basis.local_only() && local_boundary(&mut self.matched, data.len()) {
                            synchronize(self.wire, self.matched)?;
                        }
                        return Ok(());
                    }
                }
                if let Some(codec) = &mut self.codec
                    && data.len() >= MIN_BLOCK
                {
                    decode(codec, self.wire, data, &mut self.scratch)?;
                } else {
                    self.wire.read_exact(data)?;
                }
                Ok(())
            },
            |data| {
                hasher.update(data);
                Ok(())
            },
            |data, _| {
                // Closing the socket alone can leave many compressed blocks
                // buffered in TLS or TCP. Stop before writing the next one.
                if self.cancelled.load(Ordering::Relaxed) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Download canceled",
                    ));
                }
                output.write_all(data)
            },
            copied,
        )
    }
}

// On large files three bounded buffers let reading, hashing and writing
// proceed concurrently. One worker owns the hash state, preserving order.
pub(super) fn pipeline<T: Send>(
    mut bytes: u64,
    buffer: &mut [u8],
    mut fill: impl FnMut(&mut [u8]) -> io::Result<()> + Send,
    mut process: impl FnMut(&mut [u8]) -> io::Result<T> + Send,
    mut write: impl FnMut(&[u8], T) -> io::Result<()>,
    mut copied: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    if bytes < PIPELINE_MIN {
        while bytes != 0 {
            let count = bytes.min(buffer.len() as u64) as usize;
            let chunk = &mut buffer[..count];
            fill(chunk)?;
            let processed = process(chunk)?;
            write(chunk, processed)?;
            copied(count as u64)?;
            bytes -= count as u64;
        }
        return Ok(());
    }
    let mut spare = vec![0; 2 * buffer.len()];
    thread::scope(|scope| {
        let (recycle, available) = mpsc::sync_channel(3);
        let (submit, filled) = mpsc::sync_channel::<(&mut [u8], usize)>(3);
        let (finish, ready) = mpsc::sync_channel(3);
        let (second, third) = spare.split_at_mut(buffer.len());
        for buf in [buffer, second, third] {
            recycle.send(buf).expect("room for all three buffers");
        }
        let reader = thread::Builder::new().spawn_scoped(scope, move || -> io::Result<()> {
            while bytes > 0 {
                let Ok(buffer) = available.recv() else { break };
                let count = bytes.min(buffer.len() as u64) as usize;
                fill(&mut buffer[..count])?;
                if submit.send((buffer, count)).is_err() {
                    break;
                }
                bytes -= count as u64;
            }
            Ok(())
        })?;
        let processor = thread::Builder::new().spawn_scoped(scope, move || -> io::Result<()> {
            for (buffer, count) in filled {
                let processed = process(&mut buffer[..count])?;
                if finish.send((buffer, count, processed)).is_err() {
                    break;
                }
            }
            Ok(())
        })?;
        let result = (|| -> Result<()> {
            for (buffer, count, processed) in &ready {
                write(&buffer[..count], processed)?;
                copied(count as u64)?;
                let _ = recycle.send(buffer);
            }
            Ok(())
        })();
        drop(ready);
        drop(recycle);
        let processed = processor
            .join()
            .map_err(|_| anyhow::anyhow!("File checksum worker stopped"))?;
        let filled = reader
            .join()
            .map_err(|_| anyhow::anyhow!("File reader stopped"))?;
        result
            .and(processed.context("Processing file data"))
            .and(filled.context("Reading file data"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::time::Duration;

    fn hash() -> digest::Context {
        digest::Context::new(&digest::SHA256)
    }

    #[test]
    fn usb3_compression_tracks_savings_and_actual_write_time() {
        for (rate, micros) in [
            (Usb3Speed::Gbps5, 1677),
            (Usb3Speed::Gbps10, 838),
            (Usb3Speed::Gbps20, 419),
        ] {
            let cost = WireCost::new(rate);
            assert_eq!(cost.micros(), micros);
            let mut budget = CompressionBudget::default();
            assert!(budget.probe(&cost));
            // Saving half a MiB does not justify a 1 ms encode at line rate.
            budget.record(&cost, Duration::from_millis(1), CHUNK / 2);
            for _ in 0..3 {
                assert!(!budget.probe(&cost));
            }
            assert!(budget.probe(&cost));
            budget.record(&cost, Duration::from_millis(1), CHUNK / 2);
            assert_eq!(budget.skip, if micros < 1000 { 31 } else { 7 });
            assert!(!budget.probe(&cost));
            // A slower receiver can bring the next probe forward.
            cost.observe(Duration::from_millis(8));
            assert!(budget.probe(&cost));
            budget.record(&cost, Duration::from_millis(1), CHUNK / 2);
            assert_eq!(budget.misses, 0);
            // A single stalled write cannot leave the estimate unbounded.
            cost.observe(Duration::MAX);
            assert!(cost.micros() <= 100_000);
        }
    }

    #[test]
    fn local_progress_accounts_for_short_tails_and_rejects_mismatched_replies() -> Result<()> {
        let mut total = LOCAL_INTERVAL - 3;
        assert!(!local_boundary(&mut total, 2));
        assert!(local_boundary(&mut total, CHUNK));
        assert!(!local_boundary(&mut total, 1));
        for reply in [total, total - 1] {
            let mut wire = Cursor::new([0; 16]);
            wire.get_mut()[8..].copy_from_slice(&reply.to_be_bytes());
            let result = synchronize(&mut wire, total);
            assert_eq!(result.is_ok(), reply == total);
            assert_eq!(&wire.get_ref()[..8], &total.to_be_bytes());
        }
        Ok(())
    }

    fn send(data: &[u8], compressed: bool, verify: bool) -> Result<Vec<u8>> {
        let mut wire = Cursor::new(Vec::new());
        let mut tx = Sender::new(&mut wire, vec![0; CHUNK], compressed, None);
        let mut hasher = hash();
        let mut progress = 0;
        tx.file(
            &mut Cursor::new(data),
            data.len() as u64,
            verify,
            None,
            &mut hasher,
            |n| {
                progress += n;
                Ok(())
            },
        )?;
        tx.wire.flush()?;
        drop(tx);
        assert_eq!(progress, data.len() as u64);
        assert_eq!(
            hasher.finish().as_ref(),
            digest::digest(&digest::SHA256, data).as_ref()
        );
        Ok(wire.into_inner())
    }

    #[test]
    fn incompressible_video_backs_off_and_probes_again_on_content_change() {
        let mut sampling = Sampling::default();
        let mut block = vec![0xff; CHUNK];
        let mut probes = 0;
        for _ in 0..1024 {
            if sampling.probe(&block) {
                probes += 1;
                sampling.record(false);
            }
        }
        assert!((32..=40).contains(&probes));
        block.fill(0);
        assert!(sampling.probe(&block));
        sampling.record(true);
        block.fill(0xff);
        assert!(sampling.probe(&block));
    }

    #[test]
    fn mixed_payload_uses_both_encodings_and_counts_original_bytes() -> Result<()> {
        let mut data = vec![b'a'; 5 * CHUNK + MIN_BLOCK - 1];
        let mut seed = 123456u32;
        for byte in &mut data[CHUNK..2 * CHUNK] {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte = seed as u8;
        }
        // The header looks compressible but the full block isn't.
        data.copy_within(CHUNK..2 * CHUNK, 2 * CHUNK);
        data[2 * CHUNK..2 * CHUNK + SAMPLE].fill(0);
        let raw = send(&data, false, true)?;
        assert_eq!(raw, data);
        let encoded = send(&data, true, true)?;
        assert_eq!(send(&data, true, false)?, encoded);
        let wire = &encoded[..];
        let prefix = |s: &[u8]| u32::from_be_bytes(s[..4].try_into().unwrap()) as usize;
        let first = prefix(wire);
        assert!((1..CHUNK / 10).contains(&first));
        let second = &wire[4 + first..];
        assert_eq!(prefix(second), 0);
        assert_eq!(prefix(&second[4 + CHUNK..]), 0);
        assert!(encoded.len() < 3 * CHUNK);
        let mut output = Vec::new();
        let mut hasher = hash();
        let mut copied = 0;
        let mut wire = Cursor::new(encoded);
        Receiver::new(&mut wire, true, &AtomicBool::new(false)).file(
            &mut output,
            data.len() as u64,
            None,
            &mut hasher,
            |n| {
                copied += n;
                Ok(())
            },
        )?;
        assert_eq!(wire.position(), wire.get_ref().len() as u64);
        assert_eq!(data.len() as u64, copied);
        assert_eq!(output, data);
        assert_eq!(
            hasher.finish().as_ref(),
            digest::digest(&digest::SHA256, &data).as_ref()
        );
        Ok(())
    }

    #[test]
    fn cancellation_stops_even_when_the_compressed_file_is_already_buffered() -> Result<()> {
        let data = vec![b'x'; 5 * CHUNK];
        let encoded = send(&data, true, true)?;
        let cancelled = AtomicBool::new(false);
        let mut source = Cursor::new(encoded);
        let mut rx = Receiver::new(&mut source, true, &cancelled);
        let mut output = Vec::new();
        let error = rx
            .file(&mut output, data.len() as u64, None, &mut hash(), |_| {
                cancelled.store(true, Ordering::Relaxed);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            error.downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(output, data[..CHUNK]);
        Ok(())
    }

    #[test]
    fn malformed_or_wrong_sized_blocks_are_rejected_before_writing() -> Result<()> {
        let data = [7; MIN_BLOCK + 1];
        let valid = send(&data, true, true)?;
        assert!(valid.len() < data.len());
        let mut trailing = valid.clone();
        trailing.push(1);
        trailing[..4].copy_from_slice(&((valid.len() - 3) as u32).to_be_bytes());
        let mut corrupt = valid.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        for (bytes, size) in [
            (&valid[..], MIN_BLOCK), // expands past the approved size
            (&valid[..], MIN_BLOCK + 2),
            (&valid[..valid.len() - 1], data.len()),
            (&corrupt[..], data.len()),
            (&trailing[..], data.len()),
            (&[255; 4][..], data.len()),
            (&[0; 4][..], data.len()),
        ] {
            let mut output = Vec::new();
            let cancelled = AtomicBool::new(false);
            let mut bytes = Cursor::new(bytes.to_owned());
            let mut rx = Receiver::new(&mut bytes, true, &cancelled);
            assert!(
                rx.file(&mut output, size as u64, None, &mut hash(), |_| panic!(
                    "invalid progress"
                ))
                .is_err()
            );
            assert!(output.is_empty());
            assert!(rx.scratch.len() <= size);
        }
        Ok(())
    }

    #[test]
    fn tiny_files_share_writes_without_changing_legacy_bytes() -> Result<()> {
        #[derive(Default)]
        struct Count {
            bytes: Vec<u8>,
            writes: usize,
        }
        impl Read for Count {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("unexpected reply on a legacy transfer")
            }
        }
        impl Write for Count {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.bytes.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut output = Count::default();
        {
            let mut tx = Sender::new(&mut output, vec![0; CHUNK], false, None);
            for i in 0..=255u8 {
                tx.file(
                    &mut Cursor::new([i; 128]),
                    128,
                    true,
                    None,
                    &mut hash(),
                    |_| Ok(()),
                )?;
                tx.wire.write_all(&[i; 32])?;
            }
            tx.wire.flush()?;
        }
        assert_eq!(output.writes, 1);
        for i in 0..=255u8 {
            let offset = i as usize * 160;
            assert_eq!(&output.bytes[offset..offset + 160], &[i; 160]);
        }
        Ok(())
    }

    #[test]
    fn read_ahead_overlaps_writes_and_stops_on_disk_failure() {
        let (started, observed) = mpsc::channel();
        let mut reads = 0;
        let result = pipeline(
            PIPELINE_MIN,
            &mut vec![0; CHUNK],
            |_| {
                reads += 1;
                started.send(reads).unwrap();
                Ok(())
            },
            |_| Ok(Block::Wire(0)),
            |_, _| {
                for index in 1..=3 {
                    assert_eq!(
                        observed.recv_timeout(Duration::from_secs(2)).unwrap(),
                        index
                    );
                }
                Err(io::ErrorKind::StorageFull.into())
            },
            |_| panic!("unwritten bytes counted"),
        );
        assert_eq!(
            result.unwrap_err().downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::StorageFull
        );
        assert_eq!(reads, 3);
    }
}
