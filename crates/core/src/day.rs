//! What was recorded in a day, as a timeline to move in.

use nvr_device::{DateTime, EventKind, Moment, Recording, RecordingKind, seconds, time_at};

/// Seconds to see before something happens.
const BEFORE: i64 = 5;
/// Motion that stops for less is still the same: cameras split it in many files.
const SAME_MOTION: i64 = 30;
/// Seconds the recording of an event may take to start.
const LATE: i64 = 30;
/// Of a moment in the timeline, from [`BEFORE`] it, as only its start is known.
const MOMENT: i64 = 30;
const SECONDS: i64 = 86_400;

/// Midnight.
pub fn day_start(year: i32, month: u32, day: u32) -> DateTime {
    DateTime {
        year: year as u16,
        month: month as u8,
        day: day as u8,
        hour: 0,
        minute: 0,
        second: 0,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Day {
    start: DateTime,
    /// By when they start.
    files: Vec<Recording>,
    /// What was noticed apart from the files, from when to when.
    moments: Vec<(i64, i64)>,
    /// Where each motion starts.
    motions: Vec<i64>,
}

/// One of the files, by its place, and the time in it to start from.
pub type Spot = (usize, DateTime);

impl Day {
    /// `start` is its midnight, and the files come as the device gives them, by time.
    pub fn new(start: DateTime, files: Vec<Recording>) -> Self {
        let motions = motions(&files, &[]);
        Self { start, files, moments: vec![], motions }
    }

    /// The same, with what the device noticed in it.
    pub fn with(mut self, moments: &[Moment]) -> Self {
        let about_camera = moments.iter().filter(|m| m.kind != EventKind::Storage);
        let from = about_camera.map(|m| seconds(m.at) - BEFORE);
        self.moments = from.map(|from| (from, from + MOMENT)).collect();
        self.motions = motions(&self.files, &self.moments);
        self
    }

    pub fn start(&self) -> DateTime {
        self.start
    }

    pub fn files(&self) -> &[Recording] {
        &self.files
    }

    /// A time of the day, from 0 to 1. Never in the next one.
    pub fn time(&self, at: f32) -> DateTime {
        let last = (SECONDS - 1) as f64;
        time_at(seconds(self.start) + (f64::from(at.clamp(0.0, 1.0)) * last) as i64)
    }

    /// The same, but the end of the day is the start of the next one.
    pub fn edge(&self, at: f32) -> DateTime {
        time_at(seconds(self.start) + (f64::from(at) * SECONDS as f64).round() as i64)
    }

    /// Where the first and the last motion start, from 0 to 1.
    pub fn motion_ends(&self) -> Option<(f32, f32)> {
        let start = seconds(self.start);
        let place = |at: &i64| ((at - start) as f32 / SECONDS as f32).clamp(0.0, 1.0);
        Some((place(self.motions.first()?), place(self.motions.last()?)))
    }

    /// Where the next motion starts, or the one before.
    pub fn motion(&self, now: DateTime, forward: bool) -> Option<DateTime> {
        let now = seconds(now);
        let found = if forward {
            self.motions.iter().find(|at| **at > now)
        } else {
            // Soon after the start of one, the one before it.
            self.motions.iter().rfind(|at| **at < now - BEFORE)
        };
        found.map(|at| time_at(*at))
    }

    /// From a time on, keeping it within what was recorded.
    pub fn moved(&self, from: DateTime, by: i64) -> Option<DateTime> {
        let first = self.files.first()?.from;
        let last = self.files.iter().map(|f| f.to).max()?;
        // A file may end before it starts, if the clock was set meanwhile.
        let (first, last) = (seconds(first), seconds(last));
        Some(time_at((seconds(from) + by).min(last).max(first)))
    }

    /// Where each file is, from 0 to 1, and then what goes over them. One that began the day
    /// before starts at 0.
    pub fn spans(&self) -> impl Iterator<Item = (f32, f32, RecordingKind)> + '_ {
        let start = seconds(self.start);
        let place = move |at: i64| ((at - start) as f32 / SECONDS as f32).clamp(0.0, 1.0);
        let files = self.files.iter().map(|f| (seconds(f.from), seconds(f.to), f.kind));
        let moments = self.moments.iter().map(|(from, to)| (*from, *to, RecordingKind::Motion));
        files.chain(moments).map(move |(from, to, kind)| (place(from), place(to), kind))
    }

    /// The file recorded at a time.
    fn at(&self, time: DateTime) -> Option<Spot> {
        at(&self.files, time)
    }

    /// The file recorded at a time, or the next one.
    pub fn from(&self, time: DateTime) -> Option<Spot> {
        let next = || self.files.iter().position(|f| f.from > time);
        self.at(time).or_else(|| next().map(|i| (i, self.files[i].from)))
    }

    /// The file recorded at a time, or the end of what comes before. If nothing does, the
    /// next one.
    pub fn back_from(&self, time: DateTime) -> Option<Spot> {
        let before = || {
            let i = self.files.iter().rposition(|f| f.to <= time)?;
            let end = time_at(seconds(self.files[i].to) - BEFORE);
            Some((i, self.files[i].from.max(end)))
        };
        self.at(time).or_else(before).or_else(|| self.from(time))
    }

    /// For an event, from a few seconds before it. `None` if the device has no recording of
    /// it, or is still making it.
    pub fn around(&self, event: DateTime) -> Option<Spot> {
        let files = &self.files;
        let (last, before) = (time_at(seconds(event) + LATE), time_at(seconds(event) - BEFORE));
        let during = files.iter().position(|f| f.to > event && f.from <= last)?;
        if files[during].from <= before {
            return Some((during, before));
        }
        // The seconds before are in the file before, if it was recorded all along.
        let joined = |i: &usize| seconds(files[*i].to) >= seconds(files[during].from) - 1;
        let earlier = at(&files[..during], before).filter(|(i, _)| joined(i));
        Some(earlier.unwrap_or((during, files[during].from)))
    }

    /// The files to play one after the other, without what those before already cover.
    pub fn queue(&self, first: usize) -> Vec<Recording> {
        let mut queue: Vec<Recording> = vec![];
        for file in self.files.iter().skip(first) {
            if queue.last().is_none_or(|last| file.to > last.to) {
                queue.push(file.clone());
            }
        }
        queue
    }
}

fn at(files: &[Recording], time: DateTime) -> Option<Spot> {
    files.iter().position(|f| f.from <= time && time < f.to).map(|i| (i, time))
}

fn motions(files: &[Recording], moments: &[(i64, i64)]) -> Vec<i64> {
    let files =
        files.iter().filter(|f| matches!(f.kind, RecordingKind::Motion | RecordingKind::Alarm));
    let mut all: Vec<_> = files.map(|f| (seconds(f.from), seconds(f.to))).collect();
    all.extend(moments);
    all.sort_by_key(|(from, _)| *from);
    let mut starts = vec![];
    let mut end = i64::MIN;
    for (from, to) in all {
        if from > end.saturating_add(SAME_MOTION) {
            starts.push(from);
        }
        end = end.max(to);
    }
    starts
}

#[cfg(test)]
mod tests {
    use nvr_device::RecordingKind::*;

    use super::*;

    const DAY: (i32, u32, u32) = (2026, 1, 2);

    /// In seconds of the day.
    fn day(files: &[(i64, i64, RecordingKind)]) -> (Day, i64) {
        let start = day_start(DAY.0, DAY.1, DAY.2);
        let zero = seconds(start);
        let file = |&(from, to, kind)| Recording {
            id: format!("{from}"),
            from: time_at(zero + from),
            to: time_at(zero + to),
            kind,
            bytes: None,
        };
        (Day::new(start, files.iter().map(file).collect()), zero)
    }

    fn busy() -> (Day, i64) {
        day(&[
            (0, 100, Continuous),
            (100, 120, Motion),
            (120, 140, Continuous),
            (140, 150, Motion),
            (300, 310, Motion),
        ])
    }

    #[test]
    fn events() {
        let (day, zero) = busy();
        let found = |at| day.around(time_at(zero + at)).map(|(i, t)| (i, seconds(t) - zero));
        assert_eq!(found(50), Some((0, 45)));
        assert_eq!(found(2), Some((0, 0)), "nothing before it");
        assert_eq!(found(101), Some((0, 96)), "from the file before");
        assert_eq!(found(290), Some((4, 300)), "a late start");
        assert_eq!(found(200), None);
        assert_eq!(found(310), None, "still being recorded");
    }

    #[test]
    fn motion() {
        let (day, zero) = busy();
        let to =
            |now, forward| day.motion(time_at(zero + now), forward).map(|at| seconds(at) - zero);
        assert_eq!([to(0, true), to(100, true), to(300, true)], [Some(100), Some(300), None]);
        assert_eq!([to(400, false), to(303, false), to(102, false)], [Some(300), Some(100), None]);
        let (first, last) = day.motion_ends().unwrap();
        assert!((first * 86_400.0 - 100.0).abs() < 0.1 && (last * 86_400.0 - 300.0).abs() < 0.1);
    }

    #[test]
    fn moments_in_a_long_file() {
        let (day, zero) = day(&[(0, 80_000, Other)]);
        let moment = |at, kind| Moment { at: time_at(zero + at), kind };
        let day = day.with(&[
            moment(5000, EventKind::Person),
            moment(1040, EventKind::Motion),
            moment(1000, EventKind::Motion),
            moment(3000, EventKind::Storage),
        ]);
        let next = |now| day.motion(time_at(zero + now), true).map(|at| seconds(at) - zero);
        assert_eq!([next(0), next(995), next(4995)], [Some(995), Some(4995), None]);
        assert_eq!(day.spans().map(|s| s.2).collect::<Vec<_>>(), [Other, Motion, Motion, Motion]);
        // Played as one, all the same.
        assert_eq!(day.queue(0).len(), 1);
        assert_eq!(day.with(&[]).motion_ends(), None);
    }

    #[test]
    fn moving() {
        let (day, zero) = busy();
        let spot = |found: Option<Spot>| found.map(|(i, t)| (i, seconds(t) - zero));
        let time = |at| time_at(zero + at);
        assert_eq!(spot(day.from(time(130))), Some((2, 130)));
        assert_eq!(spot(day.from(time(200))), Some((4, 300)), "the next one");
        assert_eq!(spot(day.from(time(400))), None);
        assert_eq!(spot(day.back_from(time(200))), Some((3, 145)), "the end of the one before");
        let moved = |from, by| day.moved(time(from), by).map(|t| seconds(t) - zero);
        assert_eq!([moved(50, 10), moved(50, -90), moved(50, 900)], [Some(60), Some(0), Some(310)]);
        let (late, zero) = self::day(&[(500, 600, Manual)]);
        let found = late.back_from(time_at(zero + 10)).map(|(i, t)| (i, seconds(t) - zero));
        assert_eq!(found, Some((0, 500)), "nothing before");
        assert_eq!(self::day(&[]).0.moved(late.start(), 5), None);
    }

    #[test]
    fn plays_each_part_once() {
        let (day, _) = day(&[(0, 100, Continuous), (20, 40, Motion), (90, 150, Motion)]);
        let ids = |first| day.queue(first).into_iter().map(|f| f.id).collect::<Vec<_>>();
        assert_eq!(ids(0), ["0", "90"]);
        assert_eq!(ids(1), ["20", "90"]);
        assert_eq!(ids(3), [""; 0]);
    }

    #[test]
    fn places() {
        let hour = 3600;
        let (day, zero) = day(&[
            (-hour, hour, Motion),
            (6 * hour, 12 * hour, Alarm),
            (23 * hour, 30 * hour, Other),
        ]);
        let spans: Vec<_> = day.spans().collect();
        assert_eq!(
            spans,
            [(0.0, 1.0 / 24.0, Motion), (0.25, 0.5, Alarm), (23.0 / 24.0, 1.0, Other)]
        );
        assert_eq!(seconds(day.time(1.0)) - zero, SECONDS - 1);
        assert_eq!(seconds(day.edge(1.0)) - zero, SECONDS);
        assert_eq!(day.time(0.0), day.start());
    }
}
