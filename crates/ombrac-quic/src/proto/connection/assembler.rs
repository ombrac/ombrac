use std::{
    collections::{BTreeMap, VecDeque},
    mem,
};

use bytes::{Buf, Bytes, BytesMut};

/// Puts the frames of a stream back in order
///
/// Nearly all data arrives in order and goes straight to `ready`, where reading it costs nothing.
/// Data that arrives after a gap is copied into larger blocks. That gives the buffers of the
/// received datagrams back early, and leaves few pieces to handle when the gap is filled, even if
/// that takes a round trip in which tens of thousands of packets arrive.
#[derive(Debug, Default)]
pub(super) struct Assembler {
    /// Data up to `ready_end`, in order
    ready: VecDeque<Bytes>,
    /// Small frames that follow `ready`, joined
    tail: BytesMut,
    /// The first offset that has not arrived
    ready_end: u64,
    /// Data beyond `ready_end` by its offset. Blocks don't overlap, but may touch.
    waiting: BTreeMap<u64, BytesMut>,
    /// Total size of `waiting`
    waiting_len: usize,
    /// Number of bytes read by the application
    bytes_read: u64,
}

impl Assembler {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Reset to the initial state
    pub(super) fn reinit(&mut self) {
        self.clear();
        self.ready_end = 0;
        self.bytes_read = 0;
    }

    /// Get the next chunk
    pub(super) fn read(&mut self, max_length: usize) -> Option<Chunk> {
        let offset = self.bytes_read;
        if self.ready.is_empty() && !self.tail.is_empty() {
            self.ready.push_back(mem::take(&mut self.tail).freeze());
        }
        let front = self.ready.front_mut()?;
        let bytes = if front.len() > max_length {
            front.split_to(max_length)
        } else {
            self.ready.pop_front()?
        };
        self.bytes_read += bytes.len() as u64;
        Some(Chunk { offset, bytes })
    }

    /// Store a frame from a packet with a payload of `allocation_size` bytes
    pub(super) fn insert(
        &mut self,
        mut offset: u64,
        mut bytes: Bytes,
        allocation_size: usize,
    ) -> Result<(), TooManyGaps> {
        debug_assert!(bytes.len() <= allocation_size);

        let known = self.ready_end.saturating_sub(offset);
        if known >= bytes.len() as u64 {
            return Ok(());
        }
        bytes.advance(known as usize);
        offset += known;

        if offset > self.ready_end {
            return self.insert_waiting(offset, &bytes);
        }

        self.ready_end += bytes.len() as u64;
        self.push_ready(bytes, allocation_size);
        if !self.waiting.is_empty() {
            self.release();
        }
        Ok(())
    }

    fn push_ready(&mut self, bytes: Bytes, allocation_size: usize) {
        // A small frame would keep the buffer of a whole packet, and a stream that nobody reads
        // could collect a lot of them.
        let backlog = !self.ready.is_empty() || !self.tail.is_empty();
        if backlog && bytes.len() < allocation_size / 4 {
            self.tail.extend_from_slice(&bytes);
            return;
        }
        if !self.tail.is_empty() {
            self.ready.push_back(mem::take(&mut self.tail).freeze());
        }
        self.ready.push_back(bytes);
    }

    /// Move what follows on `ready_end` out of `waiting`
    fn release(&mut self) {
        while let Some(entry) = self.waiting.first_entry() {
            let known = match self.ready_end.checked_sub(*entry.key()) {
                Some(known) => known as usize,
                None => break,
            };
            let mut block = entry.remove();
            self.waiting_len -= block.len();
            if known < block.len() {
                block.advance(known);
                self.ready_end += block.len() as u64;
                let size = block.len();
                self.push_ready(block.freeze(), size);
            }
        }
    }

    fn insert_waiting(&mut self, mut offset: u64, mut bytes: &[u8]) -> Result<(), TooManyGaps> {
        while !bytes.is_empty() {
            // Skip what the block before this has, or append to it
            if let Some((&start, block)) = self.waiting.range_mut(..=offset).next_back() {
                let end = start + block.len() as u64;
                if end > offset {
                    let known = ((end - offset) as usize).min(bytes.len());
                    offset += known as u64;
                    bytes = &bytes[known..];
                    continue;
                }
            }
            let gap = self
                .waiting
                .range(offset..)
                .next()
                .map_or(usize::MAX, |(&next, _)| (next - offset) as usize);
            let (new, rest) = bytes.split_at(gap.min(bytes.len()));
            self.waiting_len += new.len();
            match self.waiting.range_mut(..offset).next_back() {
                Some((&start, block))
                    if start + block.len() as u64 == offset
                        && block.len() + new.len() <= MAX_BLOCK =>
                {
                    block.extend_from_slice(new);
                }
                // The block before this is full, so more is likely to come.
                Some((&start, block))
                    if start + block.len() as u64 == offset && block.len() >= MAX_BLOCK / 2 =>
                {
                    let mut block = BytesMut::with_capacity(MAX_BLOCK);
                    block.extend_from_slice(new);
                    self.waiting.insert(offset, block);
                }
                _ => {
                    self.waiting.insert(offset, BytesMut::from(new));
                }
            }
            offset += new.len() as u64;
            bytes = rest;
        }

        let limit = MIN_BLOCK_LIMIT + self.waiting_len / BYTES_PER_BLOCK;
        // Twice the limit, so that a peer can't make us join blocks for every frame.
        if self.waiting.len() > 2 * limit {
            self.join_blocks();
            if self.waiting.len() > limit {
                return Err(TooManyGaps);
            }
        }
        Ok(())
    }

    /// Join blocks without a gap between them
    fn join_blocks(&mut self) {
        let mut last: Option<(u64, BytesMut)> = None;
        for (offset, block) in mem::take(&mut self.waiting) {
            match &mut last {
                Some((start, data))
                    if *start + data.len() as u64 == offset
                        && data.len() + block.len() <= MAX_BLOCK =>
                {
                    data.extend_from_slice(&block);
                }
                _ => {
                    if let Some((start, data)) = last.replace((offset, block)) {
                        self.waiting.insert(start, data);
                    }
                }
            }
        }
        self.waiting.extend(last);
    }

    /// Number of bytes consumed by the application
    pub(super) fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// Discard all buffered data
    pub(super) fn clear(&mut self) {
        self.ready.clear();
        self.tail = BytesMut::new();
        self.waiting.clear();
        self.waiting_len = 0;
    }
}

/// A chunk of data from the receive stream
#[derive(Debug, PartialEq, Eq)]
pub struct Chunk {
    /// The offset in the stream
    pub offset: u64,
    /// The contents of the chunk
    pub bytes: Bytes,
}

/// Error indicating that the peer sent too many small frames with gaps between them
#[derive(Debug)]
pub(crate) struct TooManyGaps;

/// Largest block that data after a gap is collected in
const MAX_BLOCK: usize = 64 * 1024;

/// Blocks that a stream may always have waiting
///
/// Limits what a peer can make us spend on tiny frames with gaps between them.
const MIN_BLOCK_LIMIT: usize = 1024;

/// One more block may wait for this much waiting data
///
/// Less than a packet holds. A queue that overflows may drop every second packet of a full window,
/// which then all arrive with gaps in between.
const BYTES_PER_BLOCK: usize = 512;

#[cfg(test)]
mod tests {
    use super::*;

    fn next(x: &mut Assembler, size: usize) -> Option<Bytes> {
        x.read(size).map(|chunk| chunk.bytes)
    }

    fn insert(x: &mut Assembler, offset: u64, bytes: &'static [u8]) {
        x.insert(offset, Bytes::from_static(bytes), bytes.len())
            .unwrap();
    }

    fn read_all(x: &mut Assembler) -> Vec<u8> {
        std::iter::from_fn(|| next(x, usize::MAX))
            .flatten()
            .collect()
    }

    #[test]
    fn in_order() {
        let mut x = Assembler::new();
        assert_eq!(next(&mut x, 32), None);
        insert(&mut x, 0, b"123");
        assert_eq!(next(&mut x, 1).unwrap(), &b"1"[..]);
        assert_eq!(next(&mut x, 3).unwrap(), &b"23"[..]);
        insert(&mut x, 3, b"456");
        insert(&mut x, 6, b"789");
        assert_eq!(next(&mut x, 32).unwrap(), &b"456"[..]);
        assert_eq!(x.read(32).unwrap().offset, 6);
        assert_eq!(next(&mut x, 32), None);
        assert_eq!(x.bytes_read(), 9);
    }

    #[test]
    fn overlaps() {
        // Every pair of ranges in a short stream, followed by all of it
        const DATA: &[u8] = b"0123456789";
        let ranges = || (0..10usize).flat_map(|a| (a + 1..=10).map(move |b| (a, b)));
        for (a, b) in ranges() {
            for (c, d) in ranges() {
                let mut x = Assembler::new();
                insert(&mut x, a as u64, &DATA[a..b]);
                insert(&mut x, c as u64, &DATA[c..d]);
                insert(&mut x, a as u64, &DATA[a..b]);
                let unique = (0..10)
                    .filter(|i| (a..b).contains(i) || (c..d).contains(i))
                    .count();
                let ready = (x.ready_end - x.bytes_read) as usize;
                assert_eq!(ready + x.waiting_len, unique, "{a}..{b} {c}..{d}");
                insert(&mut x, 0, DATA);
                assert_eq!(read_all(&mut x), DATA, "{a}..{b} {c}..{d}");
                assert_eq!(x.waiting_len, 0);
            }
        }
    }

    #[test]
    fn old_data_is_ignored() {
        let mut x = Assembler::new();
        insert(&mut x, 0, b"1234");
        assert_eq!(read_all(&mut x), b"1234");
        insert(&mut x, 0, b"1234");
        assert_eq!(next(&mut x, 32), None);
        insert(&mut x, 2, b"3456");
        assert_eq!(read_all(&mut x), b"56");
    }

    #[test]
    fn a_window_after_a_gap_needs_few_blocks() {
        const PACKET: usize = 1400;
        let mut x = Assembler::new();
        let data = Bytes::from(vec![7; PACKET]);
        for i in 1..20_000u64 {
            x.insert(i * PACKET as u64, data.clone(), PACKET).unwrap();
        }
        assert!(x.waiting.len() < 500);
        assert_eq!(next(&mut x, 32), None);
        x.insert(0, data, PACKET).unwrap();
        assert_eq!(read_all(&mut x).len(), 20_000 * PACKET);
    }

    #[test]
    fn every_second_packet_may_be_missing() {
        const PACKET: usize = 1150;
        let mut x = Assembler::new();
        let data = Bytes::from(vec![7; PACKET]);
        for i in (1..60_000u64).step_by(2) {
            x.insert(i * PACKET as u64, data.clone(), PACKET).unwrap();
        }
        for i in (0..60_000u64).step_by(2) {
            x.insert(i * PACKET as u64, data.clone(), PACKET).unwrap();
        }
        assert_eq!(read_all(&mut x).len(), 60_000 * PACKET);
    }

    #[test]
    fn tiny_frames_with_gaps_are_refused() {
        let mut x = Assembler::new();
        let frame = Bytes::from_static(b"x");
        let refused = (0..10_000u64).find(|i| x.insert(1 + 2 * i, frame.clone(), 1200).is_err());
        assert!(refused.is_some_and(|i| i < 3 * MIN_BLOCK_LIMIT as u64));
    }

    #[test]
    fn tiny_frames_after_one_gap_are_joined() {
        let mut x = Assembler::new();
        // From the end to the start, so that none can be appended to the one before
        for i in (1..10_000u64).rev() {
            x.insert(i, Bytes::from_static(b"x"), 1200).unwrap();
        }
        insert(&mut x, 0, b"x");
        assert_eq!(read_all(&mut x).len(), 10_000);
    }

    #[test]
    fn unread_tiny_frames_are_joined() {
        let mut x = Assembler::new();
        for i in 0..10_000u64 {
            x.insert(i, Bytes::from_static(b"x"), 1200).unwrap();
        }
        assert!(x.ready.len() <= 2);
        assert_eq!(read_all(&mut x).len(), 10_000);
    }
}
