use std::time::{Duration, Instant};

use str0m::bwe::{Bitrate, BweKind};
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime};
use str0m::rtp::{RawPacket, RtpHeader, Ssrc};
use str0m::{Event, Rtc, RtcError};

mod common;
use common::{TestRtc, connect_l_r_with_rtc, init_crypto_default, init_log, progress};

/// L sends audio only, in frame mode, with BWE on; R gives TWCC feedback, in RTP mode
/// when `rtp_mode`.
fn audio_peers(rtp_mode: bool) -> (TestRtc, TestRtc, Ssrc) {
    init_log();
    init_crypto_default();

    let now = Instant::now();
    let rtc_l = Rtc::builder()
        .enable_raw_packets(true)
        .enable_bwe(Some(Bitrate::kbps(300)))
        .build(now);
    let rtc_r = Rtc::builder()
        .set_rtp_mode(rtp_mode)
        .enable_raw_packets(true)
        .build(now);
    let (mut l, mut r) = connect_l_r_with_rtc(rtc_l, rtc_r);
    l.set_forced_time_advance(Duration::from_micros(100));
    r.set_forced_time_advance(Duration::from_micros(100));

    let mid = "aud".into();
    let ssrc: Ssrc = 1.into();
    l.direct_api().declare_media(mid, MediaKind::Audio);
    l.direct_api().declare_stream_tx(ssrc, None, mid, None);
    r.direct_api().declare_media(mid, MediaKind::Audio);
    r.direct_api().expect_stream_rx(ssrc, None, mid, None);
    r.direct_api().enable_twcc_feedback();
    l.bwe().set_bitrate(Bitrate::ZERO, Bitrate::mbps(2));

    let max = l.last.max(r.last);
    l.last = max;
    r.last = max;
    (l, r, ssrc)
}

/// Writes an 80 byte Opus frame every 20 ms for `duration`; returns the frames written.
fn send_audio(l: &mut TestRtc, r: &mut TestRtc, duration: Duration) -> Result<usize, RtcError> {
    let pt = l
        .rtc
        .codec_config()
        .find(|p| p.spec().codec == Codec::Opus)
        .map(|p| p.pt())
        .expect("opus");
    let mid = "aud".into();
    let end = l.duration() + duration;
    let mut written = 0;
    let mut write_at = l.last;
    while l.duration() < end {
        if l.last >= write_at {
            write_at = l.last + Duration::from_millis(20);
            let wallclock = l.start + l.duration();
            let time = MediaTime::new(written as u64 * 960, Frequency::FORTY_EIGHT_KHZ);
            l.writer(mid)
                .unwrap()
                .write(pt, wallclock, time, vec![1u8; 80])?;
            written += 1;
        }
        progress(l, r)?;
    }
    Ok(written)
}

fn sent(l: &TestRtc) -> Vec<RtpHeader> {
    l.events
        .iter()
        .filter_map(|(_, event)| match event {
            Event::RawPacket(p) => match p.as_ref() {
                RawPacket::RtpTx(header, _) => Some(header.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Once audio has been sent, probes pad on its SSRC as libwebrtc does: the media's next
/// sequence number, the last media packet's time and PT, no marker. SSRC 0 is not used:
/// Firefox binds an SSRC 0 packet carrying a MID to that m-line and remakes its receive
/// stream.
#[test]
fn probes_pad_on_the_audio_ssrc_once_audio_was_sent() -> Result<(), RtcError> {
    let (mut l, mut r, ssrc) = audio_peers(true);
    let written = send_audio(&mut l, &mut r, Duration::from_secs(12))?;

    let sent = sent(&l);
    let first_media = sent
        .iter()
        .position(|h| h.ssrc == ssrc && !h.has_padding)
        .expect("media sent");
    assert!(
        !sent[first_media..].iter().any(|h| *h.ssrc == 0),
        "no SSRC 0 probe after media"
    );

    let audio: Vec<&RtpHeader> = sent.iter().filter(|h| h.ssrc == ssrc).collect();
    let padding = audio.iter().filter(|h| h.has_padding).count();
    assert!(padding >= 5, "probes pad on the audio SSRC: {padding}");
    for pair in audio.windows(2) {
        assert_eq!(
            pair[1].sequence_number,
            pair[0].sequence_number.wrapping_add(1),
            "one sequence for media and padding"
        );
    }
    let mut last_media: Option<&RtpHeader> = None;
    for h in &audio {
        if h.has_padding {
            let media = last_media.expect("padding after media");
            assert_eq!(h.timestamp, media.timestamp, "the last media packet's time");
            assert_eq!(
                h.payload_type, media.payload_type,
                "the last media packet's PT"
            );
            assert!(!h.marker);
        } else {
            last_media = Some(h);
        }
    }

    // R gets every frame, and the padding as nothing.
    let received: Vec<usize> = r
        .events
        .iter()
        .filter_map(|(_, event)| match event {
            Event::RtpPacket(p) if p.header.ssrc == ssrc => Some(p.payload.len()),
            _ => None,
        })
        .collect();
    assert_eq!(received.iter().filter(|len| **len == 80).count(), written);
    assert!(received.iter().all(|len| *len == 80 || *len == 0));

    assert!(
        l.events.iter().any(|(_, event)| matches!(event,
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. })
                if *estimate > Bitrate::kbps(300)
        )),
        "the probes measure capacity"
    );
    Ok(())
}

/// Audio is padded only while a probe cluster runs, not to fill the desired bitrate.
#[test]
fn audio_is_padded_only_in_probe_clusters() -> Result<(), RtcError> {
    let (mut l, mut r, ssrc) = audio_peers(true);
    send_audio(&mut l, &mut r, Duration::from_secs(12))?;
    let padding: Vec<Instant> = l
        .events
        .iter()
        .filter_map(|(at, event)| match event {
            Event::RawPacket(p) => match p.as_ref() {
                RawPacket::RtpTx(h, _) if h.ssrc == ssrc && h.has_padding => Some(*at),
                _ => None,
            },
            _ => None,
        })
        .collect();
    // Clusters are short bursts some seconds apart: most of the 12 s has none.
    let busy_seconds = padding
        .iter()
        .map(|at| at.duration_since(l.start).as_secs())
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    assert!(busy_seconds <= 6, "padding in {busy_seconds} of 12 seconds");
    Ok(())
}

/// A frame-mode receiver takes padding on the media SSRC as padding: every frame
/// arrives, none of them empty, with no discontinuity.
#[test]
fn a_frame_mode_receiver_makes_no_frame_of_padding() -> Result<(), RtcError> {
    let (mut l, mut r, ssrc) = audio_peers(false);
    let written = send_audio(&mut l, &mut r, Duration::from_secs(12))?;
    let padding = sent(&l)
        .iter()
        .filter(|h| h.ssrc == ssrc && h.has_padding)
        .count();
    assert!(padding >= 5, "probes pad on the audio SSRC: {padding}");

    let frames: Vec<_> = r
        .events
        .iter()
        .filter_map(|(_, event)| match event {
            Event::MediaData(data) => Some(data),
            _ => None,
        })
        .collect();
    assert!(frames.iter().all(|data| data.data.len() == 80));
    assert!(frames.iter().all(|data| data.contiguous));
    // The last frame may still be on its way.
    assert!(frames.len() + 1 >= written, "{} of {written}", frames.len());
    Ok(())
}
