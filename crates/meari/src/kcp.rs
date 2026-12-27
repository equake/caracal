//! KCP: what makes UDP reliable here. <https://github.com/skywind3000/kcp>
//!
//! Only the state. What is to be sent comes out of [`Kcp::output`].

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

const CONVERSATION: u32 = 12;
const PUSH: u8 = 81;
const ACK: u8 = 82;
const ASK_WINDOW: u8 = 83;
const TELL_WINDOW: u8 = 84;
const HEADER: usize = 24;
const PAYLOAD: usize = 1176;
const WINDOW: usize = 1024;
const RESEND: Duration = Duration::from_millis(300);
/// Of acknowledgements in one datagram, as the app does.
const TOGETHER: usize = 16;

struct Sent {
    fragment: u8,
    data: Vec<u8>,
    at: Instant,
    times: u32,
}

pub struct Kcp {
    start: Instant,
    next_out: u32,
    sent: BTreeMap<u32, Sent>,
    /// `None` until the start of a message comes.
    next_in: Option<u32>,
    /// What came too early.
    early: BTreeMap<u32, (u8, Vec<u8>)>,
    message: Vec<u8>,
    /// Each with how many segments it took.
    messages: VecDeque<(Vec<u8>, usize)>,
    /// In the messages not taken yet, and in the one not whole yet.
    unread: usize,
    pieces: usize,
    /// Whether the other side may think that there is no room.
    full: bool,
    acks: Vec<(u32, u32)>,
    output: Vec<Vec<u8>>,
    /// Whether anything came at all.
    heard: bool,
    /// When the last piece of something large came, as pictures are.
    large: Option<Instant>,
    /// Since when one is missing.
    gap: Option<Instant>,
}

struct Segment<'a> {
    command: u8,
    fragment: u8,
    time: u32,
    number: u32,
    unacknowledged: u32,
    data: &'a [u8],
}

fn split(mut raw: &[u8]) -> Option<Vec<Segment<'_>>> {
    let mut all = vec![];
    while raw.len() >= HEADER {
        let word = |at: usize| u32::from_le_bytes(raw[at..at + 4].try_into().expect("4 bytes"));
        let end = HEADER.checked_add(word(20) as usize)?;
        if word(0) != CONVERSATION || !(PUSH..=TELL_WINDOW).contains(&raw[4]) || end > raw.len() {
            return None;
        }
        all.push(Segment {
            command: raw[4],
            fragment: raw[5],
            time: word(8),
            number: word(12),
            unacknowledged: word(16),
            data: &raw[HEADER..end],
        });
        raw = &raw[end..];
    }
    // What is left is too short for another. The apps add a zero, and by the relay a camera adds a
    // byte of any value.
    (!all.is_empty()).then_some(all)
}

impl Kcp {
    pub fn new(now: Instant) -> Self {
        Self {
            start: now,
            next_out: 0,
            sent: BTreeMap::new(),
            next_in: None,
            early: BTreeMap::new(),
            message: vec![],
            messages: VecDeque::new(),
            unread: 0,
            pieces: 0,
            full: false,
            acks: vec![],
            output: vec![],
            heard: false,
            large: None,
            gap: None,
        }
    }

    fn segment(&self, command: u8, fragment: u8, time: u32, number: u32, data: &[u8]) -> Vec<u8> {
        let window = self.room() as u16;
        let mut out = CONVERSATION.to_le_bytes().to_vec();
        out.extend([command, fragment]);
        out.extend(window.to_le_bytes());
        for word in [time, number, self.next_in.unwrap_or(0), data.len() as u32] {
            out.extend(word.to_le_bytes());
        }
        out.extend_from_slice(data);
        out
    }

    fn room(&self) -> usize {
        WINDOW.saturating_sub(self.early.len() + self.unread)
    }

    fn time(&self, now: Instant) -> u32 {
        (now - self.start).as_millis() as u32
    }

    pub fn send(&mut self, message: &[u8], now: Instant) {
        let parts: Vec<_> = message.chunks(PAYLOAD).collect();
        for (i, part) in parts.iter().enumerate() {
            let fragment = (parts.len() - 1 - i) as u8;
            let number = self.next_out;
            self.next_out += 1;
            self.output.push(self.segment(PUSH, fragment, self.time(now), number, part));
            self.sent.insert(number, Sent { fragment, data: part.to_vec(), at: now, times: 0 });
        }
    }

    /// `false` if it is something else.
    pub fn receive(&mut self, raw: &[u8], now: Instant) -> bool {
        let Some(segments) = split(raw) else { return false };
        self.heard = true;
        for segment in segments {
            self.sent = self.sent.split_off(&segment.unacknowledged);
            match segment.command {
                PUSH => self.push(&segment, now),
                ACK => _ = self.sent.remove(&segment.number),
                ASK_WINDOW => {
                    let answer = self.segment(TELL_WINDOW, 0, self.time(now), self.next_out, &[]);
                    self.output.push(answer);
                }
                _ => {}
            }
        }
        true
    }

    fn push(&mut self, segment: &Segment<'_>, now: Instant) {
        let number = segment.number;
        let first = self.next_in.unwrap_or(number);
        // No room: it comes again.
        if number >= first.saturating_add(WINDOW.saturating_sub(self.unread) as u32) {
            return;
        }
        self.acks.push((number, segment.time));
        if segment.data.len() >= PAYLOAD / 2 {
            self.large = Some(now);
        }
        if self.next_in.is_some_and(|next| number < next) {
            return;
        }
        self.early.entry(number).or_insert_with(|| (segment.fragment, segment.data.to_vec()));
        if self.next_in.is_none() {
            let start = self.early.iter().find(|(_, (_, data))| data.starts_with(&[0xFF, 1]));
            let Some((&start, _)) = start else { return };
            self.early = self.early.split_off(&start);
            self.next_in = Some(start);
        }
        self.join();
        self.gap = if self.early.is_empty() { None } else { self.gap.or(Some(now)) };
    }

    fn join(&mut self) {
        let Some(mut next) = self.next_in else { return };
        let before = next;
        while let Some((fragment, data)) = self.early.remove(&next) {
            self.message.extend(data);
            next += 1;
            self.pieces += 1;
            if fragment == 0 {
                let pieces = std::mem::take(&mut self.pieces);
                self.unread += pieces;
                self.messages.push_back((std::mem::take(&mut self.message), pieces));
            }
        }
        if next != before {
            self.gap = None;
        }
        self.next_in = Some(next);
    }

    pub fn large(&self) -> Option<Instant> {
        self.large
    }

    /// How long something has been missing.
    pub fn waiting(&self, now: Instant) -> Duration {
        self.gap.map_or(Duration::ZERO, |since| now - since)
    }

    /// Gives up on what is missing, up to the first segment that `resume` takes.
    pub fn skip(&mut self, resume: impl Fn(&[u8]) -> bool) -> bool {
        let Some((&start, _)) = self.early.iter().find(|(_, (_, data))| resume(data)) else {
            return false;
        };
        self.early = self.early.split_off(&start);
        self.message.clear();
        self.pieces = 0;
        self.next_in = Some(start);
        self.gap = None;
        self.join();
        true
    }

    /// The other side stops sending while too many are left here.
    pub fn message(&mut self) -> Option<Vec<u8>> {
        let (message, pieces) = self.messages.pop_front()?;
        self.unread -= pieces;
        Some(message)
    }

    /// The datagrams to send now.
    pub fn output(&mut self, now: Instant) -> Vec<Vec<u8>> {
        // It would only ask after some seconds.
        if self.full && self.room() >= WINDOW / 4 {
            self.full = false;
            let tell = self.segment(TELL_WINDOW, 0, self.time(now), self.next_out, &[]);
            self.output.push(tell);
        }
        self.full |= self.room() < WINDOW / 8;
        let mut out = std::mem::take(&mut self.output);
        let acks = std::mem::take(&mut self.acks);
        for some in acks.chunks(TOGETHER) {
            out.push(some.iter().flat_map(|(n, t)| self.segment(ACK, 0, *t, *n, &[])).collect());
        }
        // The way to a camera may take seconds to open, and then nothing is to be waited for.
        let slower = if self.heard { 3 } else { 0 };
        let late: Vec<u32> = self
            .sent
            .iter()
            .filter(|(_, s)| now - s.at >= RESEND * (1 << s.times.min(slower)))
            .map(|(number, _)| *number)
            .collect();
        for number in late {
            let time = self.time(now);
            let Some(mut sent) = self.sent.remove(&number) else { continue };
            out.push(self.segment(PUSH, sent.fragment, time, number, &sent.data));
            sent.at = now;
            sent.times += 1;
            self.sent.insert(number, sent);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(i: usize) -> Vec<u8> {
        let mut data = vec![0xFF, 1];
        data.extend((0..i * 700).map(|b| (b + i) as u8));
        data
    }

    #[test]
    fn survives_loss_disorder_and_repetition() {
        let mut now = Instant::now();
        let (mut camera, mut ours) = (Kcp::new(now), Kcp::new(now));
        (0..12).for_each(|i| camera.send(&message(i), now));
        let mut luck = 1u32;
        let mut lose = || {
            luck = luck.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (luck >> 16).is_multiple_of(3)
        };
        let mut came = vec![];
        for round in 0..200 {
            now += Duration::from_millis(50);
            let mut there = camera.output(now);
            there.reverse();
            // The start is not to be lost: before it, nothing is known to be missing.
            for data in there.iter().filter(|_| round == 0 || !lose()) {
                assert!(ours.receive(data, now) && ours.receive(data, now));
            }
            came.extend(std::iter::from_fn(|| ours.message()));
            for data in ours.output(now).iter().filter(|_| !lose()) {
                assert!(camera.receive(data, now));
            }
        }
        // Reversed, so it starts with the last message: the others are past.
        assert_eq!(came, [message(11)]);
        (12..20).for_each(|i| camera.send(&message(i), now));
        came.clear();
        for _ in 0..200 {
            now += Duration::from_millis(50);
            let mut there = camera.output(now);
            there.reverse();
            there.iter().filter(|_| !lose()).for_each(|data| _ = ours.receive(data, now));
            came.extend(std::iter::from_fn(|| ours.message()));
            for data in ours.output(now).iter().filter(|_| !lose()) {
                camera.receive(data, now);
            }
        }
        assert_eq!(came, (12..20).map(message).collect::<Vec<_>>());
        assert!(camera.sent.is_empty());
    }

    #[test]
    fn stops_the_other_side_while_nobody_reads() {
        let now = Instant::now();
        let (mut camera, mut ours) = (Kcp::new(now), Kcp::new(now));
        let window = |data: &[u8]| usize::from(u16::from_le_bytes([data[6], data[7]]));
        (0..WINDOW + 10).for_each(|_| camera.send(&message(1), now));
        camera.output(now).iter().for_each(|d| _ = ours.receive(d, now));
        let said = ours.output(now);
        assert_eq!(window(said.last().unwrap()), 0);
        said.iter().for_each(|d| _ = camera.receive(d, now));
        assert_eq!(camera.sent.len(), 10, "there was no room for these");
        assert_eq!(std::iter::from_fn(|| ours.message()).count(), WINDOW);
        let said = ours.output(now);
        assert_eq!((said.len(), said[0][4], window(&said[0])), (1, TELL_WINDOW, WINDOW));
        assert!(ours.output(now).is_empty());
        camera.output(now + RESEND).iter().for_each(|d| _ = ours.receive(d, now));
        assert_eq!(std::iter::from_fn(|| ours.message()).count(), 10);
    }

    #[test]
    fn gives_up_on_what_never_comes() {
        let now = Instant::now();
        let (mut camera, mut ours) = (Kcp::new(now), Kcp::new(now));
        (1..5).for_each(|i| camera.send(&message(i), now));
        let all = camera.output(now);
        // The second message is in two, and loses its first.
        all.iter().enumerate().filter(|(i, _)| *i != 1).for_each(|(_, d)| _ = ours.receive(d, now));
        assert_eq!(ours.message(), Some(message(1)));
        assert_eq!(ours.message(), None);
        assert!(ours.waiting(now + Duration::from_secs(2)) >= Duration::from_secs(2));
        assert!(!ours.skip(|data| data.starts_with(b"no")));
        assert!(ours.skip(|data| data.starts_with(&[0xFF, 1])));
        assert_eq!(ours.message(), Some(message(3)));
        assert_eq!(ours.message(), Some(message(4)));
        assert_eq!(ours.waiting(now), Duration::ZERO);
    }

    #[test]
    fn refuses_what_is_damaged() {
        let now = Instant::now();
        let mut kcp = Kcp::new(now);
        kcp.send(b"\xFF\x01abc", now);
        let good = kcp.output(now).remove(0);
        for cut in 0..good.len() {
            assert!(!Kcp::new(now).receive(&good[..cut], now), "{cut}");
        }
        let mut long = good.clone();
        long[20..24].fill(0xFF);
        assert!(!Kcp::new(now).receive(&long, now));
        for more in [&[0][..], &[7], &[1, 2, 3, 0]] {
            let mut kcp = Kcp::new(now);
            assert!(kcp.receive(&[&good[..], more].concat(), now));
            assert_eq!(kcp.message().unwrap(), b"\xFF\x01abc");
        }
    }
}
