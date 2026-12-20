//! Pictures and sound out of RTP packets: H.264, H.265 and G.711.

use bytes::Bytes;

use crate::rtsp::{AudioCodec, Packet, ParameterSets, RecordedTime, VideoCodec};

struct Rtp<'a> {
    marker: bool,
    _payload_type: u8,
    seq: u16,
    timestamp: u32,
    recorded_at: Option<RecordedTime>,
    payload: &'a [u8],
}

fn parse_rtp(packet: &[u8]) -> Option<Rtp<'_>> {
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        return None;
    }
    let csrc = usize::from(packet[0] & 0x0f) * 4;
    let mut offset = 12 + csrc;
    let mut recorded_at = None;
    if packet[0] & 0x10 != 0 {
        let header_end = offset.checked_add(4)?;
        if header_end > packet.len() {
            return None;
        }
        let profile = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let words = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        let data = header_end;
        let extension_end = data.checked_add(words.checked_mul(4)?)?;
        if extension_end > packet.len() {
            return None;
        }
        if profile == 0xABAC && words >= 3 {
            let extension = &packet[data..data + 12];
            let seconds = u32::from_be_bytes(extension[0..4].try_into().ok()?);
            let fraction = u32::from_be_bytes(extension[4..8].try_into().ok()?);
            let (unix_seconds, nanosecond) = ntp_to_unix(seconds, fraction);
            let flags = extension[8];
            recorded_at = Some(RecordedTime {
                unix_seconds,
                nanosecond,
                clean: flags & 0x80 != 0,
                end: flags & 0x40 != 0,
                discontinuity: flags & 0x20 != 0,
                terminal: flags & 0x10 != 0,
            });
        }
        offset = extension_end;
    }
    if offset > packet.len() {
        return None;
    }
    let marker = packet[1] & 0x80 != 0;
    let payload_type = packet[1] & 0x7f;
    let seq = u16::from_be_bytes([packet[2], packet[3]]);
    let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let mut end = packet.len();
    if packet[0] & 0x20 != 0 {
        let padding = *packet.last()? as usize;
        if padding == 0 || padding > end - offset {
            return None;
        }
        end -= padding;
    }
    Some(Rtp {
        marker,
        _payload_type: payload_type,
        seq,
        timestamp,
        recorded_at,
        payload: &packet[offset..end],
    })
}

fn ntp_to_unix(seconds: u32, fraction: u32) -> (i64, u32) {
    let unix_seconds = i64::from(seconds) - 2_208_988_800;
    let nanosecond = ((u64::from(fraction) * 1_000_000_000) >> 32) as u32;
    (unix_seconds, nanosecond)
}

fn start_code(out: &mut Vec<u8>) {
    out.extend_from_slice(&[0, 0, 0, 1]);
}

/// Puts the pictures back together, as Annex-B.
pub(crate) struct Depacketizer {
    codec: VideoCodec,
    params: ParameterSets,
    au: AccessUnit,
    current_ts: Option<u32>,
    last_seq: Option<u16>,
    /// The type of the NAL unit that comes in parts, and what came of it.
    fu: Option<(u8, Vec<u8>)>,
    drop_until_key: bool,
}

/// What a NAL unit is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Nal {
    Key,
    Vps,
    Sps,
    Pps,
    Other,
}

/// How a payload carries NAL units.
enum Packing {
    Single,
    Aggregation,
    Fragment,
    /// Pictures are lost without it.
    Unsupported,
    Ignored,
}

/// Where both codecs differ.
impl VideoCodec {
    /// Of a NAL unit, and of a payload.
    fn header(self) -> usize {
        match self {
            Self::H264 => 1,
            Self::H265 => 2,
        }
    }

    fn type_of(self, first: u8) -> u8 {
        match self {
            Self::H264 => first & 0x1f,
            Self::H265 => (first >> 1) & 0x3f,
        }
    }

    fn nal(self, kind: u8) -> Nal {
        match (self, kind) {
            (Self::H264, 5) | (Self::H265, 16..=21) => Nal::Key,
            (Self::H265, 32) => Nal::Vps,
            (Self::H264, 7) | (Self::H265, 33) => Nal::Sps,
            (Self::H264, 8) | (Self::H265, 34) => Nal::Pps,
            _ => Nal::Other,
        }
    }

    fn packing(self, kind: u8) -> Packing {
        match (self, kind) {
            (Self::H264, 1..=23) | (Self::H265, 0..=47) => Packing::Single,
            (Self::H264, 24) | (Self::H265, 48) => Packing::Aggregation,
            (Self::H264, 28) | (Self::H265, 49) => Packing::Fragment,
            // STAP-B, MTAP and FU-B are not required for the common Dahua profile.
            (Self::H264, 25..=27 | 29) => Packing::Unsupported,
            _ => Packing::Ignored,
        }
    }

    /// Of the type that the header of a fragment tells.
    fn fragment_type(self, header: u8) -> u8 {
        match self {
            Self::H264 => header & 0x1f,
            Self::H265 => header & 0x3f,
        }
    }

    /// The header of the NAL unit whose fragments have this payload header.
    fn unfragmented(self, payload: &[u8], kind: u8) -> Vec<u8> {
        match self {
            Self::H264 => vec![(payload[0] & 0xe0) | kind],
            Self::H265 => vec![(payload[0] & 0x81) | (kind << 1), payload[1]],
        }
    }
}

/// A picture on its way.
#[derive(Default)]
struct AccessUnit {
    data: Vec<u8>,
    keyframe: bool,
    has_vps: bool,
    has_sps: bool,
    has_pps: bool,
    rtp_timestamp: u32,
    recorded_at: Option<RecordedTime>,
}

impl AccessUnit {
    fn start(&mut self, rtp_timestamp: u32, recorded_at: Option<RecordedTime>) {
        self.rtp_timestamp = rtp_timestamp;
        self.recorded_at = recorded_at;
    }

    fn add(&mut self, what: Nal, nal: &[u8]) {
        match what {
            Nal::Key => self.keyframe = true,
            Nal::Vps => self.has_vps = true,
            Nal::Sps => self.has_sps = true,
            Nal::Pps => self.has_pps = true,
            Nal::Other => {}
        }
        start_code(&mut self.data);
        self.data.extend_from_slice(nal);
    }

    /// With the parameter sets, if it is a key frame that came without them.
    fn finish(&mut self, codec: VideoCodec, params: &ParameterSets) -> Option<Packet> {
        let Self { mut data, keyframe, rtp_timestamp, recorded_at, has_vps, has_sps, has_pps } =
            std::mem::take(self);
        if data.is_empty() {
            return None;
        }
        // The next picture is likely to be about as large.
        self.data.reserve(if keyframe { 0 } else { data.len() });
        if keyframe {
            let mut sets = vec![];
            for (has, set) in
                [(has_vps, &params.vps), (has_sps, &params.sps), (has_pps, &params.pps)]
            {
                if let (false, Some(set)) = (has, set) {
                    start_code(&mut sets);
                    sets.extend_from_slice(set);
                }
            }
            if !sets.is_empty() {
                sets.extend_from_slice(&data);
                data = sets;
            }
        }
        let data = Bytes::from(data);
        Some(Packet::Video { codec, keyframe, rtp_timestamp, recorded_at, data })
    }
}

/// The NAL units in an aggregation payload, up to the first that is malformed.
fn aggregated(codec: VideoCodec, payload: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = &payload[codec.header()..];
    std::iter::from_fn(move || {
        let (len, after) = rest.split_first_chunk::<2>()?;
        let len = usize::from(u16::from_be_bytes(*len));
        if len < codec.header() || len > after.len() {
            log::debug!("malformed RTP aggregation packet");
            return None;
        }
        let (nal, after) = after.split_at(len);
        rest = after;
        Some(nal)
    })
}

impl Depacketizer {
    pub fn new(codec: VideoCodec, params: &ParameterSets) -> Self {
        // H.264 has none, whatever the SDP tells.
        let vps = params.vps.clone().filter(|_| codec == VideoCodec::H265);
        Self {
            codec,
            params: ParameterSets { vps, ..params.clone() },
            au: AccessUnit::default(),
            current_ts: None,
            last_seq: None,
            fu: None,
            drop_until_key: false,
        }
    }

    pub fn push(&mut self, rtp_packet: &[u8]) -> Vec<Packet> {
        let Some(rtp) = parse_rtp(rtp_packet) else { return vec![] };
        let mut out = vec![];
        if self.last_seq.is_some_and(|last| last.wrapping_add(1) != rtp.seq) {
            self.on_loss();
        }
        self.last_seq = Some(rtp.seq);
        let starts_au = self.current_ts != Some(rtp.timestamp);
        if self.current_ts.is_some() && starts_au {
            out.extend(self.au.finish(self.codec, &self.params));
            self.fu = None;
        }
        if starts_au || (self.au.data.is_empty() && self.fu.is_none()) {
            self.au.start(rtp.timestamp, rtp.recorded_at);
        } else if rtp.recorded_at.is_some() {
            self.au.recorded_at = rtp.recorded_at;
        }
        self.current_ts = Some(rtp.timestamp);
        let complete = self.add(&rtp);
        if complete && rtp.marker {
            out.extend(self.au.finish(self.codec, &self.params));
        }
        out
    }

    /// Returns whether the picture can still be used.
    fn add(&mut self, rtp: &Rtp<'_>) -> bool {
        let (codec, payload) = (self.codec, rtp.payload);
        if payload.len() < codec.header() {
            return true;
        }
        let packing = codec.packing(codec.type_of(payload[0]));
        if self.drop_until_key {
            if !starts_key(codec, &packing, payload) {
                if rtp.marker {
                    self.au = AccessUnit::default();
                }
                return false;
            }
            self.drop_until_key = false;
        }
        match packing {
            Packing::Single => self.add_nal(payload),
            Packing::Aggregation => {
                for nal in aggregated(codec, payload) {
                    self.add_nal(nal);
                }
            }
            Packing::Fragment => return self.add_fragment(rtp),
            Packing::Unsupported => {
                log::debug!("unsupported RTP packetization type");
                self.au = AccessUnit::default();
                self.drop_until_key = true;
            }
            Packing::Ignored => {}
        }
        true
    }

    fn add_fragment(&mut self, rtp: &Rtp<'_>) -> bool {
        let (codec, payload) = (self.codec, rtp.payload);
        let Some(&header) = payload.get(codec.header()) else {
            log::debug!("short RTP fragment");
            return true;
        };
        let part = &payload[codec.header() + 1..];
        let (start, end) = (header & 0x80 != 0, header & 0x40 != 0);
        let kind = codec.fragment_type(header);
        let mut nal = match self.fu.take() {
            // A new one before the previous ended means a loss.
            Some(_) if start => {
                self.au = AccessUnit::default();
                if codec.nal(kind) != Nal::Key {
                    self.drop_until_key = true;
                    return false;
                }
                self.au.start(rtp.timestamp, rtp.recorded_at);
                codec.unfragmented(payload, kind)
            }
            None if start => codec.unfragmented(payload, kind),
            Some((expected, _)) if expected != kind => {
                self.on_loss();
                return true;
            }
            Some((_, nal)) => nal,
            // Its start was lost.
            None => return true,
        };
        nal.extend_from_slice(part);
        if end {
            self.add_nal(&nal);
        } else {
            self.fu = Some((kind, nal));
        }
        true
    }

    fn add_nal(&mut self, nal: &[u8]) {
        let what = if nal.len() < self.codec.header() {
            Nal::Other
        } else {
            self.codec.nal(self.codec.type_of(nal[0]))
        };
        let set = match what {
            Nal::Vps => Some(&mut self.params.vps),
            Nal::Sps => Some(&mut self.params.sps),
            Nal::Pps => Some(&mut self.params.pps),
            _ => None,
        };
        // They come with each key frame, mostly the same.
        if let Some(set) = set
            && set.as_deref() != Some(nal)
        {
            *set = Some(nal.to_vec());
        }
        self.au.add(what, nal);
    }

    fn on_loss(&mut self) {
        self.au = AccessUnit::default();
        self.fu = None;
        self.current_ts = None;
        self.drop_until_key = true;
    }
}

fn starts_key(codec: VideoCodec, packing: &Packing, payload: &[u8]) -> bool {
    let key = |nal: &[u8]| codec.nal(codec.type_of(nal[0])) == Nal::Key;
    match packing {
        Packing::Single => key(payload),
        Packing::Aggregation => aggregated(codec, payload).any(key),
        Packing::Fragment => payload.get(codec.header()).is_some_and(|header| {
            header & 0x80 != 0 && codec.nal(codec.fragment_type(*header)) == Nal::Key
        }),
        Packing::Unsupported | Packing::Ignored => false,
    }
}

pub(crate) struct AudioDepacketizer {
    pub codec: AudioCodec,
    pub sample_rate: u32,
}

impl AudioDepacketizer {
    pub fn push(&mut self, rtp_packet: &[u8]) -> Option<Packet> {
        let rtp = parse_rtp(rtp_packet)?;
        if rtp.payload.is_empty() {
            return None;
        }
        Some(Packet::Audio {
            codec: self.codec,
            sample_rate: self.sample_rate,
            data: Bytes::copy_from_slice(rtp.payload),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn annex_b(nal: &[u8]) -> Vec<u8> {
        [&[0, 0, 0, 1], nal].concat()
    }

    fn rtp(seq: u16, ts: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x80, if marker { 0x80 } else { 0 } | 96];
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(&ts.to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(payload);
        out
    }

    fn rtp_extension(
        seq: u16,
        ts: u32,
        marker: bool,
        payload: &[u8],
        profile: u16,
        extension: &[u8],
    ) -> Vec<u8> {
        assert_eq!(extension.len() % 4, 0);
        let mut out = rtp(seq, ts, marker, &[]);
        out[0] |= 0x10;
        out.extend_from_slice(&profile.to_be_bytes());
        out.extend_from_slice(&((extension.len() / 4) as u16).to_be_bytes());
        out.extend_from_slice(extension);
        out.extend_from_slice(payload);
        out
    }

    fn abac_extension(seconds: u32, fraction: u32, flags: u8) -> [u8; 12] {
        let mut extension = [0u8; 12];
        extension[0..4].copy_from_slice(&seconds.to_be_bytes());
        extension[4..8].copy_from_slice(&fraction.to_be_bytes());
        extension[8] = flags;
        extension[9] = 7; // Cseq; the remaining bytes are padding.
        extension
    }

    #[test]
    fn converts_ntp_epoch_and_fraction_with_integers() {
        assert_eq!(ntp_to_unix(2_208_988_800, 0), (0, 0));
        assert_eq!(ntp_to_unix(2_208_988_800, 0x8000_0000), (0, 500_000_000));
        assert_eq!(ntp_to_unix(2_208_988_800, u32::MAX), (0, 999_999_999));
        assert_eq!(ntp_to_unix(2_208_988_799, 0), (-1, 0));
    }

    #[test]
    fn parses_abac_with_csrc_and_padding_and_skips_unknown_extensions() {
        let extension = abac_extension(2_208_988_801, 0x8000_0000, 0xf0);
        let payload = [0x65, 1, 2];
        let mut packet = rtp_extension(9, 1234, true, &payload, 0xABAC, &extension);
        let tail = packet.split_off(12);
        packet.extend_from_slice(&[1, 2, 3, 4]); // One CSRC entry.
        packet.extend_from_slice(&tail);
        packet[0] = 0xb1; // V=2, padding, extension and one CSRC.
        packet.extend_from_slice(&[0, 0, 3]);

        let parsed = parse_rtp(&packet).unwrap();
        assert_eq!((parsed.seq, parsed.timestamp), (9, 1234));
        assert_eq!(parsed.payload, payload);
        assert_eq!(
            parsed.recorded_at,
            Some(RecordedTime {
                unix_seconds: 1,
                nanosecond: 500_000_000,
                clean: true,
                end: true,
                discontinuity: true,
                terminal: true,
            })
        );

        let unknown = rtp_extension(10, 1235, true, &payload, 0x1234, &[0xaa; 12]);
        let parsed = parse_rtp(&unknown).unwrap();
        assert_eq!(parsed.payload, payload);
        assert_eq!(parsed.recorded_at, None);
    }

    #[test]
    fn h264_single_nal_and_parameter_injection() {
        let sps = vec![0x67, 0x42, 0x00, 0x1f];
        let pps = vec![0x68, 0xce, 0x3c, 0x80];
        let params =
            ParameterSets { sps: Some(sps.clone()), pps: Some(pps.clone()), ..Default::default() };
        let mut d = Depacketizer::new(VideoCodec::H264, &params);
        let idr = vec![0x65, 0x88, 0x84];
        let packets = d.push(&rtp(1, 100, true, &idr));
        assert_eq!(packets.len(), 1);
        let Packet::Video { codec, keyframe, data, .. } = &packets[0] else { panic!() };
        assert_eq!((*codec, *keyframe), (VideoCodec::H264, true));
        let expected: Vec<u8> = [annex_b(&sps), annex_b(&pps), annex_b(&idr)].concat();
        assert_eq!(data.as_ref(), expected.as_slice());
    }

    #[test]
    fn h264_single_and_fu_a_keep_replay_metadata() {
        let extension = abac_extension(2_208_988_802, 0x4000_0000, 0x90);
        let expected = RecordedTime {
            unix_seconds: 2,
            nanosecond: 250_000_000,
            clean: true,
            end: false,
            discontinuity: false,
            terminal: true,
        };
        let mut single = Depacketizer::new(VideoCodec::H264, &ParameterSets::default());
        let packet = rtp_extension(1, 100, true, &[0x65, 1], 0xABAC, &extension);
        let packets = single.push(&packet);
        let Packet::Video { rtp_timestamp, recorded_at, .. } = &packets[0] else { panic!() };
        assert_eq!(*rtp_timestamp, 100);
        assert_eq!(*recorded_at, Some(expected));

        let mut fragmented = Depacketizer::new(VideoCodec::H264, &ParameterSets::default());
        let start = rtp_extension(2, 200, false, &[0x7c, 0x80 | 5, 0xaa], 0xABAC, &extension);
        assert!(fragmented.push(&start).is_empty());
        let end = rtp(3, 200, true, &[0x7c, 0x40 | 5, 0xbb]);
        let packets = fragmented.push(&end);
        let Packet::Video { rtp_timestamp, recorded_at, data, .. } = &packets[0] else { panic!() };
        assert_eq!(*rtp_timestamp, 200);
        assert_eq!(*recorded_at, Some(expected));
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x65, 0xaa, 0xbb]);
    }

    #[test]
    fn h264_stap_a_and_fu_a() {
        let params = ParameterSets::default();
        let mut d = Depacketizer::new(VideoCodec::H264, &params);
        let sps = [0x67, 1, 2];
        let pps = [0x68, 3];
        let idr = [0x65, 4, 5];
        let mut stap = vec![24];
        for nal in [&sps[..], &pps[..], &idr[..]] {
            stap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            stap.extend_from_slice(nal);
        }
        let packets = d.push(&rtp(1, 50, true, &stap));
        assert_eq!(packets.len(), 1);
        assert!(matches!(&packets[0], Packet::Video { keyframe: true, .. }));

        // FU-A split into two packets.
        let mut d = Depacketizer::new(VideoCodec::H264, &ParameterSets::default());
        let start = [0x7c, 0x80 | 5, 0xaa, 0xbb];
        let end = [0x7c, 0x40 | 5, 0xcc];
        assert!(d.push(&rtp(1, 70, false, &start)).is_empty());
        let packets = d.push(&rtp(2, 70, true, &end));
        assert_eq!(packets.len(), 1);
        let Packet::Video { keyframe, data, .. } = &packets[0] else { panic!() };
        assert!(keyframe);
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x65, 0xaa, 0xbb, 0xcc]);
    }

    #[test]
    fn h264_drops_after_sequence_gap_until_keyframe() {
        let mut d = Depacketizer::new(VideoCodec::H264, &ParameterSets::default());
        let p1 = rtp(1, 10, false, &[0x41, 1]);
        let p2 = rtp(3, 10, false, &[0x41, 2]);
        let p3 = rtp(4, 10, true, &[0x41, 3]);
        assert!(d.push(&p1).is_empty());
        assert!(d.push(&p2).is_empty());
        assert!(d.push(&p3).is_empty(), "corrupt frame dropped");
        let key = rtp(5, 20, true, &[0x65, 9]);
        let packets = d.push(&key);
        assert_eq!(packets.len(), 1);
        assert!(matches!(&packets[0], Packet::Video { keyframe: true, .. }));
    }

    #[test]
    fn h265_single_ap_fu_and_params() {
        let params = ParameterSets::default();
        let mut d = Depacketizer::new(VideoCodec::H265, &params);
        // IDR_W_RADL: type 19 => first byte (19 << 1) = 0x26.
        let idr = [0x26, 0x01, 0x02];
        let packets = d.push(&rtp(1, 1, true, &idr));
        assert_eq!(packets.len(), 1);
        let Packet::Video { codec, keyframe, data, .. } = &packets[0] else { panic!() };
        assert_eq!((*codec, *keyframe), (VideoCodec::H265, true));
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x26, 0x01, 0x02]);

        // FU: type 19, start/end.
        let mut d = Depacketizer::new(VideoCodec::H265, &ParameterSets::default());
        let start = [49 << 1, 0x01, 0x80 | 19, 0xaa];
        let end = [49 << 1, 0x01, 0x40 | 19, 0xbb];
        assert!(d.push(&rtp(1, 2, false, &start)).is_empty());
        let packets = d.push(&rtp(2, 2, true, &end));
        assert_eq!(packets.len(), 1);
        let Packet::Video { keyframe, data, .. } = &packets[0] else { panic!() };
        assert!(keyframe);
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x26, 0x01, 0xaa, 0xbb]);

        // AP with VPS, SPS, PPS and IDR.
        let mut d = Depacketizer::new(VideoCodec::H265, &ParameterSets::default());
        let nals: [Vec<u8>; 4] =
            [vec![32 << 1, 1], vec![33 << 1, 2], vec![34 << 1, 3], vec![19 << 1, 4]];
        let mut ap = vec![48 << 1, 1];
        for nal in &nals {
            ap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            ap.extend_from_slice(nal);
        }
        let packets = d.push(&rtp(1, 3, true, &ap));
        assert_eq!(packets.len(), 1);
        assert!(matches!(&packets[0], Packet::Video { keyframe: true, .. }));
        assert!(d.params.vps.is_some() && d.params.sps.is_some() && d.params.pps.is_some());
    }

    #[test]
    fn h265_single_ap_and_fu_keep_replay_metadata() {
        let extension = abac_extension(2_208_988_803, 0, 0x80);
        let expected = RecordedTime {
            unix_seconds: 3,
            nanosecond: 0,
            clean: true,
            end: false,
            discontinuity: false,
            terminal: false,
        };
        let idr = [0x26, 0x01, 0x02];

        let mut single = Depacketizer::new(VideoCodec::H265, &ParameterSets::default());
        let packet = rtp_extension(1, 10, true, &idr, 0xABAC, &extension);
        let packets = single.push(&packet);
        assert!(matches!(
            &packets[0],
            Packet::Video { rtp_timestamp: 10, recorded_at: Some(time), .. } if *time == expected
        ));

        let mut aggregation = Depacketizer::new(VideoCodec::H265, &ParameterSets::default());
        let mut ap = vec![48 << 1, 1];
        ap.extend_from_slice(&(idr.len() as u16).to_be_bytes());
        ap.extend_from_slice(&idr);
        let packet = rtp_extension(2, 20, true, &ap, 0xABAC, &extension);
        let packets = aggregation.push(&packet);
        assert!(matches!(
            &packets[0],
            Packet::Video { rtp_timestamp: 20, recorded_at: Some(time), .. } if *time == expected
        ));

        let mut fragmented = Depacketizer::new(VideoCodec::H265, &ParameterSets::default());
        let start = rtp_extension(3, 30, false, &[49 << 1, 1, 0x80 | 19, 0xaa], 0xABAC, &extension);
        assert!(fragmented.push(&start).is_empty());
        let end = rtp(4, 30, true, &[49 << 1, 1, 0x40 | 19, 0xbb]);
        let packets = fragmented.push(&end);
        assert!(matches!(
            &packets[0],
            Packet::Video { rtp_timestamp: 30, recorded_at: Some(time), .. } if *time == expected
        ));
    }

    #[test]
    fn g711_audio_packets_pass_through() {
        let mut d = AudioDepacketizer { codec: AudioCodec::PcmAlaw, sample_rate: 8000 };
        let packet = d.push(&rtp(1, 1, false, &[0xd5, 0x55])).unwrap();
        let Packet::Audio { codec, sample_rate, data } = packet else { panic!() };
        assert_eq!(
            (codec, sample_rate, data.as_ref()),
            (AudioCodec::PcmAlaw, 8000, &[0xd5, 0x55][..])
        );
        assert!(d.push(&rtp(2, 2, false, &[])).is_none());
    }

    #[test]
    fn ignores_bad_rtp() {
        assert!(parse_rtp(&[0u8; 5]).is_none());
        let mut wrong_version = rtp(1, 1, false, &[0x65]);
        wrong_version[0] = 0x40;
        assert!(parse_rtp(&wrong_version).is_none());
        let mut bad_padding = rtp(1, 1, false, &[0x65]);
        bad_padding[0] |= 0x20;
        bad_padding.push(9);
        assert!(parse_rtp(&bad_padding).is_none());
    }
}
