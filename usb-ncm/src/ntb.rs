//! USB CDC NCM 1.0, §§3.2–3.3 and 6.2.1. Only the 16-bit, no-CRC format
//! negotiated by the host is accepted. All integers on the wire are LE.
use crate::wire::{BENCH_DISCOVERY, DISCOVERY, DISCOVERY_PORT, DISCOVERY_V6, SESSION_PORT};
use anyhow::{Result, ensure};
pub const MAX_FRAME: usize = 1514;
pub const BASE_BLOCK: usize = 16 * 1024;
pub const USB2_BLOCK: usize = 32 * 1024;
// Largest whole number of 1024-byte SuperSpeed packets that fits NTB16.
pub const SUPER_BLOCK: usize = 63 * 1024;

pub struct Format {
    pub rx_size: usize,
    pub tx_size: usize,
    pub can_select_format: bool,
    ndp: usize,
    divisor: usize,
    remainder: usize,
    max_frames: usize,
}

fn word(b: &[u8], at: usize) -> usize {
    u16::from_le_bytes([b[at], b[at + 1]]) as usize
}

fn put(b: &mut [u8], at: usize, value: usize) {
    b[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
}

impl Format {
    #[cfg(test)]
    pub fn parse(p: &[u8]) -> Result<Self> {
        Self::with_limit(p, USB2_BLOCK)
    }

    pub fn with_limit(p: &[u8], limit: usize) -> Result<Self> {
        let limit = limit.min(SUPER_BLOCK);
        ensure!(p.len() == 28 && word(p, 0) == 28, "Invalid NCM parameters");
        ensure!(p[2] & 1 != 0, "The Mac does not offer NTB16");
        let size = |i| u32::from_le_bytes(p[i..i + 4].try_into().unwrap()) as usize;
        let rx_size = size(4).min(limit);
        let tx_size = size(16).min(limit);
        ensure!(rx_size >= 2048 && tx_size >= 2048, "NCM buffers too small");
        let divisor = word(p, 20);
        let remainder = word(p, 22);
        let alignment = word(p, 24);
        for a in [divisor, alignment] {
            ensure!(
                a.is_power_of_two() && (4..=256).contains(&a),
                "Invalid NCM alignment"
            );
        }
        ensure!(remainder < divisor, "Invalid NCM payload remainder");
        let frame_limit = if tx_size > USB2_BLOCK {
            64
        } else if tx_size > BASE_BLOCK {
            32
        } else {
            16
        };
        let max_frames = match word(p, 26) {
            0 => frame_limit,
            n => n.min(frame_limit),
        };
        let format = Self {
            rx_size,
            tx_size,
            can_select_format: p[2] & 2 != 0,
            ndp: 12usize.next_multiple_of(alignment),
            divisor,
            remainder,
            max_frames,
        };
        ensure!(
            format.frame_offset(format.table_end()) + MAX_FRAME < tx_size,
            "NCM alignment leaves too little room for an Ethernet frame"
        );
        Ok(format)
    }

    fn table_end(&self) -> usize {
        self.ndp + 8 + 4 * (self.max_frames + 1)
    }

    fn frame_offset(&self, end: usize) -> usize {
        // NCM alignment applies to the payload following the Ethernet header.
        end + (self.remainder + self.divisor - (end + 14) % self.divisor) % self.divisor
    }

    // Reserve a small pointer table up front. Keep room for a short USB
    // packet when the last datagram would end exactly on a packet boundary.
    pub fn encode(
        &self,
        buf: &mut [u8],
        seq: u16,
        packet: usize,
        mut read: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
    ) -> std::io::Result<usize> {
        let mut end = self.table_end();
        let mut count = 0;
        buf[..end].fill(0);
        while count < self.max_frames {
            let start = self.frame_offset(end);
            if start + MAX_FRAME + 1 > self.tx_size {
                break;
            }
            let len = read(&mut buf[start..start + MAX_FRAME])?;
            if len == 0 {
                break;
            }
            buf[end..start].fill(0);
            put(buf, self.ndp + 8 + 4 * count, start);
            put(buf, self.ndp + 10 + 4 * count, len);
            end = start + len;
            count += 1;
        }
        if count == 0 {
            return Ok(0);
        }
        if end.is_multiple_of(packet) {
            buf[end] = 0;
            end += 1;
        }
        buf[..4].copy_from_slice(b"NCMH");
        put(buf, 4, 12);
        put(buf, 6, seq as usize);
        put(buf, 8, end);
        put(buf, 10, self.ndp);
        buf[self.ndp..self.ndp + 4].copy_from_slice(b"NCM0");
        put(buf, self.ndp + 4, 12 + 4 * count);
        Ok(end)
    }
}

pub fn decode(block: &[u8], mut deliver: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    ensure!(
        block.len() >= 12 && &block[..4] == b"NCMH" && word(block, 4) == 12,
        "Invalid NTB16 header"
    );
    let len = word(block, 8);
    ensure!((12..=block.len()).contains(&len), "Invalid NTB16 length");
    let mut table = word(block, 10);
    // Limit both chaining and amplification even for a broken USB device.
    let mut ranges = [(0, 0); 128];
    let mut count = 0;
    let mut highest_end = 0;
    let mut tables = [(0, 0); 8];
    let mut table_count = 0;
    while table != 0 {
        ensure!(
            table_count < tables.len()
                && table >= 12
                && table + 8 <= len
                && &block[table..table + 4] == b"NCM0",
            "Invalid NDP16"
        );
        let size = word(block, table + 4);
        ensure!(
            size >= 16 && size.is_multiple_of(4) && table + size <= len,
            "Invalid NDP16 length"
        );
        for &(first, last) in &tables[..table_count] {
            ensure!(
                table >= last || table + size <= first,
                "Overlapping NDP16 tables"
            );
        }
        tables[table_count] = (table, table + size);
        table_count += 1;
        let mut terminated = false;
        for i in (table + 8..table + size).step_by(4) {
            let start = word(block, i);
            let bytes = word(block, i + 2);
            if start == 0 && bytes == 0 {
                terminated = true;
                break;
            }
            ensure!(
                count < ranges.len() && start >= 12 && bytes >= 14 && start + bytes <= len,
                "Invalid Ethernet datagram"
            );
            // Sequential frames in a large NTB need only one bounds check.
            // Unordered frames still have to clear every preceding range.
            let end = start + bytes;
            if start < highest_end {
                for &(first, last) in &ranges[..count] {
                    ensure!(
                        start >= last || end <= first,
                        "Overlapping Ethernet datagrams"
                    );
                }
            }
            highest_end = highest_end.max(end);
            ranges[count] = (start, end);
            count += 1;
        }
        ensure!(terminated, "Unterminated NDP16");
        table = word(block, table + 6);
    }
    for &(start, end) in &ranges[..count] {
        for &(first, last) in &tables[..table_count] {
            ensure!(start >= last || end <= first, "Datagram inside NDP16 table");
        }
    }
    for &(start, end) in &ranges[..count] {
        deliver(&block[start..end])?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub enum Direction {
    ToMac,
    FromMac,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Traffic {
    File,
    Desktop,
}

// Keep the temporary adapter link-local. Do not forward router advertisements,
// external traffic or unrelated services between the machines.
pub fn permitted(frame: &[u8], direction: Direction, traffic: Traffic) -> bool {
    if !(55..=MAX_FRAME).contains(&frame.len())
        || frame[12..14] != [0x86, 0xdd]
        || frame[14] >> 4 != 6
    {
        return false;
    }
    let size = u16::from_be_bytes([frame[18], frame[19]]) as usize;
    if size == 0 || size + 54 > frame.len() {
        return false;
    }
    let is_local = |a: &[u8]| a[0] == 0xfe && a[1] & 0xc0 == 0x80;
    let from = &frame[22..38];
    let to = &frame[38..54];
    let multicast = to[0] == 0xff && to[1] & 0xf == 2;
    if !is_local(to) && !multicast {
        return false;
    }
    let body = &frame[54..54 + size];
    if frame[20] == 58 && matches!(body[0], 135 | 136) {
        return frame[21] == 255
            && size >= 24
            && is_local(&body[8..24])
            && (is_local(from) || (body[0] == 135 && from == [0; 16]));
    }
    if !is_local(from) {
        return false;
    }
    let port = |i| u16::from_be_bytes([body[i], body[i + 1]]);
    match frame[20] {
        58 => size >= 8 && matches!(body[0], 128 | 129),
        // Only the two 24-byte discovery messages, sent to our link-scoped
        // group with a hop limit of one. No unicast UDP or other multicast.
        17 if traffic == Traffic::Desktop => {
            size == 32
                && frame[21] == 1
                && to == DISCOVERY_V6.octets()
                && port(0) >= 1024
                && port(2) == DISCOVERY_PORT
                && port(4) == 32
                && (&body[8..16] == DISCOVERY || &body[8..16] == BENCH_DISCOVERY)
        }
        6 if !multicast && size >= 20 => {
            let header_len = (body[12] >> 4) as usize * 4;
            if !(20..=size).contains(&header_len) {
                return false;
            }
            // Either desktop can win discovery and initiate TCP. Standalone
            // file transfers still only allow Ubuntu to open the connection.
            let request = port(2) == SESSION_PORT && port(0) >= 1024;
            let reply = port(0) == SESSION_PORT && port(2) >= 1024 && body[13] & 0x12 != 0x02;
            match (traffic, direction) {
                (Traffic::Desktop, _) => request || reply,
                (Traffic::File, Direction::ToMac) => request,
                (Traffic::File, Direction::FromMac) => reply,
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Direction::{FromMac, ToMac};

    fn permitted(packet: &[u8], direction: Direction) -> bool {
        super::permitted(packet, direction, Traffic::File)
    }

    #[test]
    fn desktop_discovery_requires_the_exact_group_port_hops_and_message() {
        let mut frame = [0u8; 86];
        frame[12..15].copy_from_slice(&[0x86, 0xdd, 0x60]);
        frame[19..24].copy_from_slice(&[32, 17, 1, 0xfe, 0x80]);
        frame[38..54].copy_from_slice(&DISCOVERY_V6.octets());
        frame[54..56].copy_from_slice(&50100u16.to_be_bytes());
        frame[56..58].copy_from_slice(&DISCOVERY_PORT.to_be_bytes());
        frame[59] = 32;
        for direction in [FromMac, ToMac] {
            for magic in [DISCOVERY, BENCH_DISCOVERY] {
                frame[62..70].copy_from_slice(magic);
                assert!(super::permitted(&frame, direction, Traffic::Desktop));
                assert!(!permitted(&frame, direction));
                for offset in [19, 21, 22, 39, 53, 57, 59, 63] {
                    let mut invalid = frame;
                    invalid[offset] ^= 1;
                    assert!(!super::permitted(&invalid, direction, Traffic::Desktop));
                }
            }
        }
    }

    fn params() -> [u8; 28] {
        [
            28, 0, 3, 0, 0, 64, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0, 0, 64, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0,
        ]
    }

    #[test]
    fn larger_blocks_obey_both_direction_and_datagram_limits() {
        let mut p = params();
        p[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        p[16..20].copy_from_slice(&49152u32.to_le_bytes());
        for (limit, expected) in [(0, 21), (3, 3), (128, 21)] {
            put(&mut p, 26, limit);
            let format = Format::parse(&p).unwrap();
            assert_eq!((format.rx_size, format.tx_size), (32768, 32768));
            let mut block = vec![0; format.tx_size];
            let mut frames = 0u8;
            let n = format
                .encode(&mut block, 4, 512, |out| {
                    frames += 1;
                    out.fill(frames);
                    Ok(MAX_FRAME)
                })
                .unwrap();
            assert_eq!(frames, expected);
            assert!(n <= format.tx_size && !n.is_multiple_of(512));
            let mut seen = 0;
            decode(&block[..n], |frame| {
                seen += 1;
                assert_eq!(frame, [seen; MAX_FRAME]);
                Ok(())
            })
            .unwrap();
            assert_eq!(seen, expected);
        }
        p[4..8].copy_from_slice(&4096u32.to_le_bytes());
        let format = Format::parse(&p).unwrap();
        assert_eq!((format.rx_size, format.tx_size), (4096, 32768));
    }

    #[test]
    fn superspeed_blocks_have_bounded_16_bit_offsets_and_1024_byte_padding() {
        let mut p = params();
        p[4..8].copy_from_slice(&65536_u32.to_le_bytes());
        p[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        let format = Format::with_limit(&p, usize::MAX).unwrap();
        assert_eq!((format.rx_size, format.tx_size), (SUPER_BLOCK, SUPER_BLOCK));
        let mut block = vec![0; SUPER_BLOCK];
        let mut sent = 0;
        let n = format
            .encode(&mut block, 1, 1024, |out| {
                sent += 1;
                out.fill(sent);
                Ok(MAX_FRAME)
            })
            .unwrap();
        assert_eq!(sent, 42);
        assert!(n > USB2_BLOCK && n <= SUPER_BLOCK && !n.is_multiple_of(1024));
        assert_eq!(word(&block, 8), n);
        let mut received = 0;
        decode(&block[..n], |frame| {
            received += 1;
            assert_eq!(frame, [received; MAX_FRAME]);
            Ok(())
        })
        .unwrap();
        assert_eq!(received, sent);

        // The device's smaller limit wins independently in each direction.
        p[4..8].copy_from_slice(&16384_u32.to_le_bytes());
        p[16..20].copy_from_slice(&49152_u32.to_le_bytes());
        put(&mut p, 26, 1);
        let format = Format::with_limit(&p, SUPER_BLOCK).unwrap();
        assert_eq!((format.rx_size, format.tx_size), (16384, 49152));
        let bytes = 1024 - format.frame_offset(format.table_end());
        let n = format
            .encode(&mut block, 2, 1024, |out| {
                out[..bytes].fill(8);
                Ok(bytes)
            })
            .unwrap();
        assert_eq!(n, 1025);
        assert_eq!(block[1024], 0);
    }

    #[test]
    fn validates_negotiation_and_pads_full_packets() {
        let mut p = params();
        for i in 0..p.len() {
            assert!(Format::parse(&p[..i]).is_err());
        }
        p[2] = 2;
        assert!(Format::parse(&p).is_err());
        p[2] = 1;
        p[20] = 3;
        assert!(Format::parse(&p).is_err());
        p[20] = 8;
        p[22] = 8;
        assert!(Format::parse(&p).is_err());
        p[22] = 2;
        p[24] = 16;
        p[26] = 1;
        let format = Format::parse(&p).unwrap();
        assert!(!format.can_select_format);
        let mut block = vec![0xff; format.tx_size];
        let bytes = 512 - format.frame_offset(format.table_end());
        let n = format
            .encode(&mut block, u16::MAX, 512, |out| {
                out[..bytes].fill(123);
                Ok(bytes)
            })
            .unwrap();
        assert_eq!(n, 513);
        assert_eq!(block[512], 0);
        assert_eq!(word(&block, 10), 16);
        assert_eq!((word(&block, 24) + 14) % 8, 2);
        decode(&block[..n], |frame| {
            assert_eq!(frame, vec![123; bytes]);
            Ok(())
        })
        .unwrap();
        put(&mut block, 24, 16);
        assert!(decode(&block[..n], |_| panic!("accepted overlapping data")).is_err());
    }

    #[test]
    fn unordered_frames_still_check_all_previous_ranges_before_delivery() {
        let format = Format::parse(&params()).unwrap();
        let mut block = vec![0; format.tx_size];
        let mut count = 0;
        let n = format
            .encode(&mut block, 1, 512, |out| {
                if count == 3 {
                    return Ok(0);
                }
                count += 1;
                out[..64].fill(count);
                Ok(64)
            })
            .unwrap();
        let first = word(&block, 20);
        let second = word(&block, 24);
        put(&mut block, 20, second);
        put(&mut block, 24, first);
        let mut frames = Vec::new();
        decode(&block[..n], |frame| {
            frames.push(frame[0]);
            Ok(())
        })
        .unwrap();
        assert_eq!(frames, [2, 1, 3]);
        // Overlaps the first entry, even though it follows the second.
        put(&mut block, 28, second + 1);
        assert!(decode(&block[..n], |_| panic!("delivered an invalid NTB")).is_err());
    }

    #[test]
    fn frames_round_trip_and_reject_invalid_blocks() {
        let format = Format::parse(&params()).unwrap();
        assert_eq!(format.rx_size, 16384);
        assert!(format.can_select_format);
        let mut block = vec![0x55; format.tx_size];
        let mut frames = [vec![12; 1514], vec![24; 90]].into_iter();
        let n = format
            .encode(&mut block, 42, 512, |out| {
                let Some(frame) = frames.next() else {
                    return Ok(0);
                };
                out[..frame.len()].copy_from_slice(&frame);
                Ok(frame.len())
            })
            .unwrap();
        assert_eq!((word(&block, 20) + 14) % 4, 0);
        let mut output = vec![];
        decode(&block[..n], |f| {
            output.push(f.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(output, [vec![12; 1514], vec![24; 90]]);
        for i in 0..n {
            assert!(
                decode(&block[..i], |_| panic!(
                    "delivered a frame from a truncated NTB"
                ))
                .is_err()
            );
        }
        put(&mut block, 18, 12);
        assert!(decode(&block[..n], |_| panic!("accepted cyclic table")).is_err());
    }

    #[test]
    fn allow_only_local_icmp_and_transfer_ports() {
        let mut packet = [0u8; 74];
        packet[12..14].copy_from_slice(&[0x86, 0xdd]);
        packet[14] = 0x60;
        packet[19] = 20;
        packet[20] = 58;
        packet[22..24].copy_from_slice(&[0xfe, 0x80]);
        packet[38..40].copy_from_slice(&[0xfe, 0x80]);
        packet[54] = 128;
        assert!(permitted(&packet, FromMac));
        packet[54] = 134;
        assert!(!permitted(&packet, FromMac));
        packet[20] = 6;
        packet[66] = 0x50;
        packet[54..56].copy_from_slice(&49123u16.to_be_bytes());
        packet[56..58].copy_from_slice(&22u16.to_be_bytes());
        assert!(!permitted(&packet, ToMac));
        packet[56..58].copy_from_slice(&48393u16.to_be_bytes());
        packet[67] = 2;
        assert!(permitted(&packet, ToMac));
        assert!(!permitted(&packet, FromMac));
        assert!(super::permitted(&packet, FromMac, Traffic::Desktop));
        assert!(super::permitted(&packet, ToMac, Traffic::Desktop));
        packet[54..56].copy_from_slice(&48393u16.to_be_bytes());
        packet[56..58].copy_from_slice(&49123u16.to_be_bytes());
        assert!(!permitted(&packet, FromMac));
        assert!(!super::permitted(&packet, FromMac, Traffic::Desktop));
        packet[67] = 0x12;
        assert!(permitted(&packet, FromMac));
        assert!(!permitted(&packet, ToMac));
        assert!(super::permitted(&packet, ToMac, Traffic::Desktop));
        packet[56..58].copy_from_slice(&22u16.to_be_bytes());
        assert!(!super::permitted(&packet, FromMac, Traffic::Desktop));
        packet[56..58].copy_from_slice(&49123u16.to_be_bytes());
        packet[66] = 0x60;
        assert!(!permitted(&packet, FromMac));
        packet[66] = 0x50;
        packet[22] = 0x20;
        assert!(!permitted(&packet, FromMac));
    }

    #[test]
    fn allows_neighbor_discovery_and_ping_but_blocks_udp() {
        let mut packet = [0u8; 78];
        packet[12..14].copy_from_slice(&[0x86, 0xdd]);
        packet[14] = 0x60;
        packet[19] = 24;
        packet[20] = 58;
        packet[21] = 255;
        packet[38..40].copy_from_slice(&[0xff, 0x02]);
        packet[54] = 135;
        packet[62..64].copy_from_slice(&[0xfe, 0x80]);
        assert!(permitted(&packet, FromMac));
        assert!(permitted(&packet, ToMac));
        packet[21] = 1;
        assert!(!permitted(&packet, ToMac));
        packet[22..24].copy_from_slice(&[0xfe, 0x80]);
        packet[54] = 128;
        assert!(permitted(&packet, ToMac));
        packet[20] = 17;
        packet[56..58].copy_from_slice(&48394u16.to_be_bytes());
        assert!(!permitted(&packet, FromMac));
    }
}
