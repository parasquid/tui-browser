# VP9/WebM streaming fixture

`video-vp9-testsrc2.webm` is a synthetic 15-second moving test pattern generated
locally with FFmpeg's `testsrc2` source; it contains no third-party footage or
audio. It is test data. FFmpeg is only needed to regenerate this fixture and is
not linked or invoked by the application.

Regenerate it with a local FFmpeg build that has the `libvpx-vp9` encoder:

```sh
ffmpeg -hide_banner -loglevel error \
  -f lavfi -i 'testsrc2=size=160x90:rate=8:duration=15' -an \
  -c:v libvpx-vp9 -profile:v 0 -pix_fmt yuv420p \
  -deadline realtime -cpu-used 8 -lag-in-frames 0 -auto-alt-ref 0 \
  -g 8 -keyint_min 8 -cluster_time_limit 1000 -cues_to_front 1 \
  -f webm video-vp9-testsrc2.webm
```

The expected stream is VP9 Profile 0, 8-bit 4:2:0, 160x90 at 8 fps, with
one-second keyframe spacing and Cues moved to the front. Verify it with
`ffprobe`, then run `mise exec -- cargo test --lib media::tests` from the
repository root. The media path's Rust dependencies are `vp9-mt` (Apache-2.0),
`tpt-kinetix-demux` and `tpt-kinetix-core` (MIT OR Apache-2.0); their active
normal/build dependency trees are permissively licensed. No FFmpeg library is
part of the application's dependency graph.
