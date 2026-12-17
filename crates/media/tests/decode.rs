use nvr_device::VideoCodec;
use nvr_dvrip_sim::Clip;
use nvr_media::Decoder;

const CLIPS: [(VideoCodec, &[u8]); 3] = [
    (VideoCodec::H264, include_bytes!("data/red.h264")),
    (VideoCodec::H265, include_bytes!("data/red.h265")),
    (VideoCodec::Mjpeg, include_bytes!("data/red.mjpeg")),
];

#[test]
fn every_codec_decodes_without_delay() {
    for (codec, data) in CLIPS {
        let mut dec = Decoder::new(codec, None).unwrap();
        let clip = Clip::parse(data, 10).unwrap();
        assert_eq!(clip.frames.len(), 5);
        for (_, packet) in &clip.frames {
            let frame = dec.decode(packet).unwrap().expect("one picture per packet");
            assert_eq!((frame.width(), frame.height()), (320, 180));
            let planes = frame.planes();
            assert_eq!((planes[1].width, planes[1].height), (160, 90));
            // Red: low U, high V.
            assert!(planes[1].data[0] < 110 && planes[2].data[0] > 220, "{codec:?}");
        }
    }
}

#[test]
fn damaged_input_is_survivable() {
    for (codec, data) in CLIPS {
        let mut dec = Decoder::new(codec, None).unwrap();
        let clip = Clip::parse(data, 10).unwrap();
        for step in 1..40 {
            for (_, packet) in &clip.frames {
                let mut bad = packet.clone();
                for b in bad.iter_mut().skip(step).step_by(step + 6) {
                    *b ^= 0x5A;
                }
                let _ = dec.decode(&bad);
                let _ = dec.decode(&bad[..bad.len() / 2]);
            }
        }
        let _ = dec.decode(&[]);
        assert!(Decoder::new(codec, None).unwrap().decode(&clip.frames[0].1).unwrap().is_some());
    }
}
