//! Bounded incremental VP9/WebM decoding for terminal presentation.

use tpt_kinetix_core::codec::{CodecId, MediaType};
use tpt_kinetix_demux::mkv_stream::{MkvEvent, MkvStream};
use vp9_mt::{Error as Vp9Error, Picture, Vp9Decoder};

const INPUT_SLICE_BYTES: usize = 16 * 1024;
const MAX_PRE_TRACK_BYTES: usize = 4 * 1024 * 1024;
const MAX_SOURCE_WIDTH: u32 = 1920;
const MAX_SOURCE_HEIGHT: u32 = 1080;

/// Return the end offset of the first complete finite WebM Cluster. A caller
/// can cache this small prefix to seed a fresh demuxer before feeding a range
/// response that begins at a later Cues Cluster.
pub fn initialization_prefix_end(bytes: &[u8]) -> Option<usize> {
    let (ebml_id, ebml_size, ebml_header) = ebml_element_at(bytes, 0)?;
    if ebml_id != 0x1A45_DFA3 || ebml_size == u64::MAX {
        return None;
    }
    let mut position = usize::try_from(ebml_size).ok()?.checked_add(ebml_header)?;
    let (segment_id, segment_size, segment_header) = ebml_element_at(bytes, position)?;
    if segment_id != 0x1853_8067 {
        return None;
    }
    position = position.checked_add(segment_header)?;
    let segment_end = if segment_size == u64::MAX {
        bytes.len()
    } else {
        position.checked_add(usize::try_from(segment_size).ok()?)?.min(bytes.len())
    };
    while position < segment_end {
        let (id, size, header) = ebml_element_at(bytes, position)?;
        let data_start = position.checked_add(header)?;
        if id == 0x1F43_B675 {
            if size == u64::MAX {
                return None;
            }
            let end = data_start.checked_add(usize::try_from(size).ok()?)?;
            return (end <= bytes.len()).then_some(end);
        }
        if size == u64::MAX {
            return None;
        }
        position = data_start.checked_add(usize::try_from(size).ok()?)?;
    }
    None
}

fn ebml_element_at(bytes: &[u8], position: usize) -> Option<(u32, u64, usize)> {
    let id_first = *bytes.get(position)?;
    let id_len = id_first.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id_bytes = bytes.get(position..position.checked_add(id_len)?)?;
    let id = id_bytes.iter().fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
    let size_position = position.checked_add(id_len)?;
    let size_first = *bytes.get(size_position)?;
    let size_len = size_first.leading_zeros() as usize + 1;
    if size_len > 8 {
        return None;
    }
    let size_bytes = bytes.get(size_position..size_position.checked_add(size_len)?)?;
    let marker_mask = (1u16 << (8 - size_len)) - 1;
    let mut size = u64::from(size_first) & u64::from(marker_mask);
    let mut unknown = size == u64::from(marker_mask);
    for byte in size_bytes.iter().skip(1) {
        size = (size << 8) | u64::from(*byte);
        unknown &= *byte == 0xFF;
    }
    Some((id, if unknown { u64::MAX } else { size }, id_len + size_len))
}

/// A displayable RGB frame and the source positions needed by a future range reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub pts_ms: i64,
    pub source_offset: u64,
    pub width: u32,
    pub height: u32,
    /// Interleaved 8-bit RGB, sized `width * height * 3`.
    pub rgb: Vec<u8>,
}

/// A WebM cue converted into an absolute byte position in the original input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekPoint {
    pub time_ms: i64,
    pub cluster_offset: u64,
    pub track_number: u64,
}

/// Playback-position clock shared by the browser event loop and video frames.
pub struct PlaybackTimeline {
    position_ms: i64,
    playing_since: Option<std::time::Instant>,
}

impl PlaybackTimeline {
    pub fn new(position_ms: i64) -> Self {
        Self {
            position_ms: position_ms.max(0),
            playing_since: None,
        }
    }

    pub fn play_at(&mut self, now: std::time::Instant) {
        self.playing_since.get_or_insert(now);
    }

    pub fn pause_at(&mut self, now: std::time::Instant) {
        self.position_ms = self.position_at(now);
        self.playing_since = None;
    }

    pub fn replay_at(&mut self, now: std::time::Instant) {
        self.position_ms = 0;
        self.playing_since = Some(now);
    }

    pub fn position_at(&self, now: std::time::Instant) -> i64 {
        let elapsed = self
            .playing_since
            .map(|started| {
                now.saturating_duration_since(started)
                    .as_millis()
                    .min(i64::MAX as u128) as i64
            })
            .unwrap_or_default();
        self.position_ms.saturating_add(elapsed)
    }

    pub fn is_playing(&self) -> bool {
        self.playing_since.is_some()
    }
}

/// Incrementally parses WebM and decodes its first VP9 video track.
///
/// `push` accepts network-sized chunks and calls `on_frame` as frames become
/// available. It never waits for end-of-file. Memory stays bounded by the
/// demuxer's 64 MiB maximum EBML leaf, at most 4 MiB before track announcement,
/// the VP9 reference frames (bounded to 1920x1080), and the selected terminal-
/// sized RGB frame. Coded dimensions above 1920x1080 are rejected before decode.
/// Audio and codecs other than 8-bit 4:2:0 VP9 are out of scope for this first
/// video path.
pub struct WebmVp9Decoder {
    demux: MkvStream,
    decoder: Vp9Decoder,
    video_stream: Option<usize>,
    max_width: u32,
    max_height: u32,
    pre_track_bytes: usize,
    cues: Vec<SeekPoint>,
    finished: bool,
}

impl WebmVp9Decoder {
    pub fn new(max_width: u32, max_height: u32) -> Self {
        Self {
            demux: MkvStream::new(),
            decoder: Vp9Decoder::with_threads(1),
            video_stream: None,
            max_width: max_width.clamp(1, MAX_SOURCE_WIDTH),
            max_height: max_height.clamp(1, MAX_SOURCE_HEIGHT),
            pre_track_bytes: 0,
            cues: Vec::new(),
            finished: false,
        }
    }

    /// Feed another portion of an HTTP body or file. `on_frame` is called for
    /// each decoded image before this method returns, so callers can display it
    /// without retaining the rest of the stream.
    pub fn push(
        &mut self,
        bytes: &[u8],
        mut on_frame: impl FnMut(VideoFrame),
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!self.finished, "cannot feed a finished WebM decoder");
        for part in bytes.chunks(INPUT_SLICE_BYTES) {
            if self.video_stream.is_none() {
                self.pre_track_bytes = self.pre_track_bytes.saturating_add(part.len());
                anyhow::ensure!(
                    self.pre_track_bytes <= MAX_PRE_TRACK_BYTES,
                    "WebM track announcement did not arrive within the 4 MiB startup budget"
                );
            }
            let events = self.demux.push(part)?;
            self.handle_events(events, &mut on_frame)?;
        }
        Ok(())
    }

    /// Mark end-of-input and flush any last container event.
    pub fn finish(&mut self, mut on_frame: impl FnMut(VideoFrame)) -> anyhow::Result<()> {
        if self.finished {
            return Ok(());
        }
        let events = self.demux.finish()?;
        self.handle_events(events, &mut on_frame)?;
        self.decoder.flush();
        self.drain_decoder(0, &mut on_frame)?;
        self.finished = true;
        Ok(())
    }

    /// Known cues. A cue is useful for a byte-range seek once the index has
    /// arrived; live or no-length WebM streams may never provide any.
    pub fn seek_points(&self) -> &[SeekPoint] {
        &self.cues
    }

    /// Return the latest cue at or before `time_ms` for downstream HTTP Range
    /// reads. A multi-track caller should check `track_number` before using it
    /// as the video restart point.
    pub fn seek_point_at_or_before(&self, time_ms: i64) -> Option<SeekPoint> {
        self.cues
            .iter()
            .filter(|cue| cue.time_ms <= time_ms)
            .max_by_key(|cue| cue.time_ms)
            .copied()
    }

    fn handle_events(
        &mut self,
        events: Vec<MkvEvent>,
        on_frame: &mut impl FnMut(VideoFrame),
    ) -> anyhow::Result<()> {
        for event in events {
            match event {
                MkvEvent::Tracks(tracks) => {
                    let (index, track) = tracks
                        .iter()
                        .enumerate()
                        .find(|(_, track)| {
                            track.media_type == MediaType::Video && track.codec == CodecId::Vp9
                        })
                        .ok_or_else(|| anyhow::anyhow!("WebM contains no VP9 video track"))?;
                    validate_source_dimensions(track.width, track.height)?;
                    self.video_stream = Some(index);
                }
                MkvEvent::Frame(frame) => {
                    if Some(frame.stream) != self.video_stream {
                        continue;
                    }
                    if frame.key {
                        let header = vp9_mt::parse_uncompressed_header(
                            &mut vp9_mt::BitReader::new(&frame.data),
                            &[(0, 0); 8],
                        )?;
                        anyhow::ensure!(
                            header.key_frame || header.intra_only,
                            "WebM marks a non-key VP9 frame as a keyframe"
                        );
                        anyhow::ensure!(
                            header.bit_depth == 8
                                && header.subsampling_x == 1
                                && header.subsampling_y == 1,
                            "only 8-bit 4:2:0 VP9 is supported"
                        );
                        validate_source_dimensions(header.width, header.height)?;
                    }
                    self.decoder.push(&frame.data, Some(frame.pts_ms))?;
                    self.drain_decoder(frame.offset, on_frame)?;
                }
                MkvEvent::Cue(cue) => {
                    if let Some(offset) = self
                        .demux
                        .segment_data_start()
                        .checked_add(cue.cluster_position)
                    {
                        self.cues.push(SeekPoint {
                            time_ms: cue.time_ms,
                            cluster_offset: offset,
                            track_number: cue.track,
                        });
                    }
                }
            }
        }
        self.cues
            .sort_by_key(|cue| (cue.time_ms, cue.cluster_offset));
        self.cues.dedup();
        Ok(())
    }

    fn drain_decoder(
        &mut self,
        source_offset: u64,
        on_frame: &mut impl FnMut(VideoFrame),
    ) -> anyhow::Result<()> {
        loop {
            match self.decoder.next_picture() {
                Ok(picture) => on_frame(to_rgb_frame(
                    picture,
                    source_offset,
                    self.max_width,
                    self.max_height,
                )?),
                Err(Vp9Error::Again | Vp9Error::Eof) => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

fn to_rgb_frame(
    picture: Picture,
    source_offset: u64,
    max_width: u32,
    max_height: u32,
) -> anyhow::Result<VideoFrame> {
    let (source_width, source_height) = (picture.width(), picture.height());
    anyhow::ensure!(
        picture.bit_depth() == 8 && picture.subsampling() == (1, 1),
        "only 8-bit 4:2:0 VP9 is supported"
    );
    validate_source_dimensions(source_width, source_height)?;

    let scale = (max_width as f64 / source_width as f64)
        .min(max_height as f64 / source_height as f64)
        .min(1.0);
    let width = ((source_width as f64 * scale).floor() as u32).max(1);
    let height = ((source_height as f64 * scale).floor() as u32).max(1);
    let rgb_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| anyhow::anyhow!("RGB output dimensions overflow"))?;
    let mut rgb = Vec::new();
    rgb.try_reserve_exact(rgb_len)?;

    let (y_plane, y_stride) = picture.plane(0);
    let (u_plane, u_stride) = picture.plane(1);
    let (v_plane, v_stride) = picture.plane(2);
    let full_range = picture.full_range();
    for dy in 0..height as usize {
        let sy = dy * source_height as usize / height as usize;
        for dx in 0..width as usize {
            let sx = dx * source_width as usize / width as usize;
            let y = y_plane[sy * y_stride + sx] as f32;
            let u = u_plane[(sy / 2) * u_stride + sx / 2] as f32 - 128.0;
            let v = v_plane[(sy / 2) * v_stride + sx / 2] as f32 - 128.0;
            let (r, g, b) = if full_range {
                (y + 1.5748 * v, y - 0.1873 * u - 0.4681 * v, y + 1.8556 * u)
            } else {
                let y = 1.1644 * (y - 16.0);
                (y + 1.7927 * v, y - 0.2132 * u - 0.5329 * v, y + 2.1124 * u)
            };
            rgb.extend_from_slice(&[
                r.round().clamp(0.0, 255.0) as u8,
                g.round().clamp(0.0, 255.0) as u8,
                b.round().clamp(0.0, 255.0) as u8,
            ]);
        }
    }
    Ok(VideoFrame {
        pts_ms: picture.pts.unwrap_or_default(),
        source_offset,
        width,
        height,
        rgb,
    })
}

fn validate_source_dimensions(width: u32, height: u32) -> anyhow::Result<()> {
    anyhow::ensure!(
        width > 0 && height > 0 && width <= MAX_SOURCE_WIDTH && height <= MAX_SOURCE_HEIGHT,
        "VP9 dimensions exceed the supported 1920x1080 decode limit"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VP9_WEBM: &[u8] =
        include_bytes!("../tests/fixtures/forms-kitchen-sink/video-vp9-testsrc2.webm");

    #[test]
    fn webm_yields_small_rgb_frames_before_end_of_stream() {
        let mut player = WebmVp9Decoder::new(120, 80);
        let mut first = None;
        let mut consumed = 0;
        for chunk in VP9_WEBM.chunks(1024) {
            consumed += chunk.len();
            player.push(chunk, |frame| first = Some(frame)).unwrap();
            if first.is_some() {
                break;
            }
        }
        let frame = first.expect("the first key frame should decode without waiting for EOF");
        assert!(
            consumed < VP9_WEBM.len(),
            "must produce a frame before the whole file arrives"
        );
        assert_eq!((frame.width, frame.height), (120, 67));
        assert_eq!(
            frame.rgb.len(),
            frame.width as usize * frame.height as usize * 3
        );
        assert!(frame.rgb.chunks_exact(3).any(|px| px != [0, 0, 0]));
        assert_eq!(frame.pts_ms, 0);
        assert!(frame.source_offset > 0);
    }

    #[test]
    fn complete_webm_produces_timed_frames_cues_and_rejects_invalid_input() {
        let mut player = WebmVp9Decoder::new(120, 80);
        let mut frames = Vec::new();
        for chunk in VP9_WEBM.chunks(733) {
            player.push(chunk, |frame| frames.push(frame)).unwrap();
        }
        player.finish(|frame| frames.push(frame)).unwrap();
        assert_eq!(frames.len(), 120);
        assert!(
            frames
                .windows(2)
                .all(|pair| pair[0].pts_ms < pair[1].pts_ms)
        );
        assert!(player.seek_points().len() >= 10);
        assert!(player.seek_point_at_or_before(5_250).unwrap().time_ms <= 5_250);

        let mut bad = WebmVp9Decoder::new(120, 80);
        assert!(bad.push(b"not an EBML stream", |_| {}).is_err());
    }

    #[test]
    fn cached_initialization_and_nonzero_cue_cluster_resume_at_the_requested_time() {
        let prefix_end = initialization_prefix_end(VP9_WEBM).expect("first finite Cluster");
        assert!(prefix_end < VP9_WEBM.len());

        let mut uninterrupted = WebmVp9Decoder::new(64, 36);
        let mut baseline = Vec::new();
        uninterrupted
            .push(VP9_WEBM, |frame| baseline.push(frame))
            .unwrap();
        let target_ms = 5_250;
        let cue = uninterrupted
            .seek_point_at_or_before(target_ms)
            .expect("front-loaded Cues");
        assert!(cue.cluster_offset > prefix_end as u64);

        let mut resumed = WebmVp9Decoder::new(64, 36);
        resumed.push(&VP9_WEBM[..prefix_end], |_| {}).unwrap();
        let mut after_seek = Vec::new();
        resumed
            .push(&VP9_WEBM[cue.cluster_offset as usize..], |frame| after_seek.push(frame))
            .unwrap();
        let frame = after_seek
            .into_iter()
            .find(|frame| frame.pts_ms >= target_ms)
            .expect("range cluster should produce a frame at or after the target");
        let expected = baseline.iter().find(|expected| expected.pts_ms == frame.pts_ms).unwrap();
        assert_eq!(frame.rgb, expected.rgb);
        assert_eq!(frame.pts_ms, 5_250);
    }

    #[test]
    fn output_dimensions_are_clamped_and_source_pixel_limits_are_enforced() {
        let player = WebmVp9Decoder::new(u32::MAX, u32::MAX);
        assert_eq!(
            (player.max_width, player.max_height),
            (MAX_SOURCE_WIDTH, MAX_SOURCE_HEIGHT)
        );
        assert!(validate_source_dimensions(MAX_SOURCE_WIDTH, MAX_SOURCE_HEIGHT).is_ok());
        assert!(validate_source_dimensions(MAX_SOURCE_WIDTH + 1, 1).is_err());
        assert!(validate_source_dimensions(1, MAX_SOURCE_HEIGHT + 1).is_err());
    }

    #[test]
    fn local_frames_follow_play_pause_resume_and_replay_clock() {
        use std::time::{Duration, Instant};

        let mut decoder = WebmVp9Decoder::new(32, 18);
        let mut frame_times = Vec::new();
        for chunk in VP9_WEBM.chunks(2048) {
            decoder
                .push(chunk, |frame| frame_times.push(frame.pts_ms))
                .unwrap();
        }
        assert!(frame_times.len() > 3);
        let origin = Instant::now();
        let mut timeline = PlaybackTimeline::new(frame_times[0]);
        timeline.play_at(origin);
        let playing_pos = timeline.position_at(origin + Duration::from_millis(375));
        let displayed = frame_times
            .iter()
            .copied()
            .take_while(|t| *t <= playing_pos)
            .last();
        assert!(displayed.is_some_and(|time| time >= 250));

        let paused_at = origin + Duration::from_millis(400);
        timeline.pause_at(paused_at);
        let held = timeline.position_at(paused_at + Duration::from_secs(3));
        assert!(held >= 400);
        assert_eq!(
            timeline.position_at(paused_at + Duration::from_secs(10)),
            held
        );

        timeline.play_at(paused_at + Duration::from_secs(10));
        assert!(
            timeline.position_at(paused_at + Duration::from_secs(10) + Duration::from_millis(250))
                > held
        );
        timeline.replay_at(paused_at + Duration::from_secs(11));
        assert_eq!(
            timeline.position_at(paused_at + Duration::from_secs(11)),
            frame_times[0]
        );
    }
}
