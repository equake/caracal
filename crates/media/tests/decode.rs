use nvr_device::VideoCodec;
use nvr_dvrip_sim::Clip;
use nvr_media::Decoder;

const CLIPS: [(VideoCodec, &[u8]); 3] = [
    (VideoCodec::H264, include_bytes!("data/red.h264")),
    (VideoCodec::H265, include_bytes!("data/red.h265")),
    (VideoCodec::Mjpeg, include_bytes!("data/red.mjpeg")),
];

#[test]
fn damaged_pictures_are_refused() {
    assert!(nvr_media::read_jpeg(b"", 320).is_err());
    assert!(nvr_media::read_jpeg(b"not a picture", 320).is_err());
}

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

/// Encoding a picture and reading it back keeps its size and colours.
#[test]
fn still_pictures() {
    for (codec, data) in CLIPS {
        let mut dec = Decoder::new(codec, None).unwrap();
        let frame = dec.decode(&Clip::parse(data, 10).unwrap().frames[0].1).unwrap().unwrap();
        let file = frame.to_jpeg(90).unwrap();
        let small = nvr_media::read_jpeg(&file, 32).unwrap();
        assert_eq!((small.width, small.data.len() as u32), (32, 32 * small.height * 3));
        let middle = (small.height / 2 * 32 + 16) as usize * 3;
        let [r, g, b] = small.data[middle..middle + 3] else { unreachable!() };
        assert!(r > 200 && g < 60 && b < 60, "{codec:?}: {r} {g} {b}");
        let read = Decoder::new(VideoCodec::Mjpeg, None).unwrap().decode(&file).unwrap().unwrap();
        assert_eq!((read.width(), read.height()), (320, 180));
        assert!(read.full_range());
        // Pure red in full range BT.601, whatever the stream used.
        let middle =
            |p: &nvr_media::Plane| p.data[(p.stride * p.height / 2 + p.width / 2) as usize] as i32;
        let yuv: Vec<_> = read.planes().iter().map(middle).collect();
        for (got, want) in yuv.iter().zip([76, 85, 255]) {
            assert!((got - want).abs() <= 4, "{codec:?}: {yuv:?}");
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
