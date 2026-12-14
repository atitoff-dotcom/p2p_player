#[test]
fn test_mp3_decode_pipeline() {
    use std::fs::File;
    use std::path::Path;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::audio::SampleBuffer;
    use symphonia::default::{get_probe, get_codecs};

    let p = Path::new("test_sample.mp3");
    if !p.exists() {
        println!("test_sample.mp3 not found, skipping");
        return;
    }
    let file = File::open(p).expect("File::open");
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = symphonia::core::probe::Hint::new();
    hint.with_extension("mp3");

    let mut probed = get_probe().format(&hint, mss, &FormatOptions::default(), &Default::default()).expect("probe format");
    let track = probed.format.default_track().expect("default_track");
    let mut decoder = get_codecs().make(&track.codec_params, &DecoderOptions::default()).expect("make decoder");
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut decoded_packets = 0;

    for _ in 0..50 {
        let pkt = match probed.format.next_packet() {
            Ok(p) => p,
            Err(e) => {
                println!("next_packet end or error: {}", e);
                break;
            }
        };
        match decoder.decode(&pkt) {
            Ok(audio_buf_ref) => {
                decoded_packets += 1;
                let spec = *audio_buf_ref.spec();
                let dur = audio_buf_ref.capacity() as u64;
                let sbuf = sample_buf.get_or_insert_with(|| SampleBuffer::<f32>::new(dur, spec));
                sbuf.copy_interleaved_ref(audio_buf_ref);
                assert!(!sbuf.samples().is_empty());
            }
            Err(e) => {
                println!("decode error: {}", e);
            }
        }
    }
    println!("Successfully decoded {} MP3 packets from test_sample.mp3!", decoded_packets);
    assert!(decoded_packets > 0);
}

#[test]
fn test_opus_decode_pipeline() {
    use std::fs::File;
    use std::path::Path;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::default::get_probe;
    use opus_rs::OpusDecoder;

    let p = Path::new("real_sample.opus");
    if !p.exists() {
        println!("real_sample.opus not found, skipping");
        return;
    }
    let file = File::open(p).expect("File::open");
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = symphonia::core::probe::Hint::new();
    hint.with_extension("ogg");
    hint.with_extension("opus");

    let mut probed = get_probe().format(&hint, mss, &FormatOptions::default(), &Default::default()).expect("probe format");
    let mut dec = OpusDecoder::new(48000, 2).expect("OpusDecoder::new");
    let mut pcm_buf = vec![0.0f32; 5760 * 2];
    let mut decoded_packets = 0;

    for _ in 0..50 {
        let pkt = match probed.format.next_packet() {
            Ok(p) => p,
            Err(e) => {
                println!("next_packet end or error: {}", e);
                break;
            }
        };
        if pkt.data.starts_with(b"OpusHead") || pkt.data.starts_with(b"OpusTags") {
            println!("Skipping header packet len={}", pkt.data.len());
            continue;
        }
        match dec.decode(&pkt.data, 5760, &mut pcm_buf) {
            Ok(n) => {
                decoded_packets += 1;
                assert!(n > 0);
            }
            Err(e) => {
                panic!("dec.decode failed on packet: {}", e);
            }
        }
    }
    println!("Successfully decoded {} packets from real_sample.opus!", decoded_packets);
    assert!(decoded_packets > 0);
}
