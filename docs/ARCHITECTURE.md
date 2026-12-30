# How KBluRay works

This explains how the player is put together and why it's built the way it is. The
code comments say what each piece does; this is the map, plus the reasons that
aren't obvious from the code.

## The pieces

```
 disc ── libbluray (+ an AACS library) ──────────────── menus, navigation, subtitles
            │ stream bytes, events, graphics
            ▼
 feeder thread ── rewrites timestamps, tags graphics with their time
            │ 60 KB chunks
            ▼
 demux thread (kbdec: FFmpeg's MPEG-TS demuxer) ── audio decoded here ──► audio queue ──► audio thread (waveOut)
            │ video packets                                                    = the master clock
            ▼
 video thread (kbdec: FFmpeg, on the GPU via D3D11VA) ── frames as Y'CbCr planes
            │
            ▼
 playback thread ── times frames against the audio clock; OpenGL: video shader + menus and subtitles
            │
            ▼
 window thread ── only the Windows message loop (keys, mouse, resize, fullscreen)
```

Three libraries do the heavy lifting, built as static libraries into `native/windows`
and linked into the exe (`build.rs`), so nothing of theirs is written to disk, and
Smart App Control and code signing see one file. Their C functions are declared in
Rust with `c_api!` (`src/dll.rs`). The C runtime is linked statically too
(`.cargo/config.toml`), one copy for all of them: libbluray reads `LIBAACS_PATH` and
`LIBBLURAY_CP` with `getenv`, so those are set with the C runtime's `_putenv_s`.

Only libbluray's two BD-J jars are unpacked, as Java loads classes from files: on
the first run to `%LOCALAPPDATA%\KBluRay\jars\<version>`, which
`LIBBLURAY_CP` points libbluray at. Each start checks them byte for byte against the
exe's copy and holds them open until exit, readable but not writable or deletable,
so what was checked is what Java loads. It removes other versions' folders and anything
else in its own; a folder a running copy holds stays until a later start.

- **libbluray 1.5.1** opens the disc, runs its menus (HDMV, and BD-J through a Java
  VM), and hands out the stream to play, plus events (playlist changes, chosen
  streams, stills) and graphics (menus and subtitles). For encrypted discs
  `bluray::find_aacs` picks the AACS library (`aacs_library`, else libaacs.dll or
  libmmbd.dll in System32) and gives libbluray its full path through `LIBAACS_PATH`
  (and `LIBBDPLUS_PATH` for libmmbd, which handles BD+ too), set before libbluray's
  C runtime reads the environment; our build loads that library or none, never
  another by name (a BD+ disc, asking for libmmbd, gets it too). BD-J has no network access, so BD-Live discs never go online (both
  one-line changes in `scripts/build-deps.sh`). Our build reads the disc's files
  unbuffered (`scripts/libbluray-uncached.patch`): through Windows' file cache, replays came
  from memory, the drive idled until it stopped the disc, and the next new read
  froze the picture ~3 s.
- **FFmpeg 9.0.2, trimmed** to what Blu-ray needs: the MPEG-TS demuxer, the BD video
  and audio decoders and their parsers, D3D11VA hardware decoding, swresample,
  libavfilter with only its deinterlacing filters (bwdif; idet, fieldmatch and decimate
  for telecined film), and the extract_extradata bitstream
  filter (VC-1's sequence header). No swscale, other filters, programs
  or network.
- **kbdec** (`kbdec/kbdec.c`): our C layer over FFmpeg. All FFmpeg struct access
  stays in C, compiled against the exact headers, so Rust needs no FFmpeg bindings,
  only a few plain C calls.

Everything else is Rust and Windows APIs: user32 for the window, opengl32 for
drawing, winmm (waveOut) for sound.

## Threads

| Thread | Owns | Does |
|---|---|---|
| main | the window | The Windows message loop, nothing else. Windows runs its own modal loop inside it while the window is dragged or resized, so anything else there would stall. Handles fullscreen and the cursor itself. |
| play | the OpenGL context | Waits for a disc (asking the drives once a second), opens it (through `open`), then the playback loop: takes decoded frames, shows each when its time comes, uploads menu/subtitle graphics, reacts to keys. When the disc fails or stops reading, back to waiting. |
| open | | Opens the disc (libbluray and an encrypted disc's start-up take up to ~20 s) while the window draws a spinner. |
| bd-feeder | the libbluray handle | The only thread that calls libbluray (apart from Java's): input, events, reads; rewrites timestamps; tags graphics. |
| demux | the FFmpeg demuxer | Reads packets; decodes audio straight into the audio queue; passes video packets on. |
| video | the FFmpeg video decoder | Decodes video packets into frames. |
| audio | the waveOut device | Plays the queue; reports what's been played, which is the clock. |
| Java (several) | | BD-J menus; they draw through libbluray's graphics callback. |

The queues between them are bounded, so a slow consumer slows the producer
instead of growing memory: 2 chunks feeder → demux, 120 video packets demux →
video, 3 frames video → play, 2 s of audio (more while video starves, see below).

## Timestamps and the clock

**One continuous timeline.** libbluray passes each clip's packets through as they
are on the disc, so timestamps jump wherever clips meet: a playlist change, a
seamless join, a menu that loops the same clip (Suzume's menu is one 60 s clip
repeated 251 times), a seek. FFmpeg and the timing logic would see time going
backwards. `rewriter.rs` fixes that on the raw 192-byte BDAV packets: each packet's
4-byte arrival timestamp (ATS) runs steadily within a clip and jumps at the first
packet of the next one. From there, packets are held until the new clip's first
PCR, the offset is changed so that PCR follows on 40 ms after the last one sent,
and all PCR/PTS/DTS are shifted by it. Everything downstream sees one timeline.

Where a play item runs on into the next (a seamless join, a menu's loop), the
playlist says how the two join, and the rewriter goes by that instead: the new
item's in-time is shown where the old one's out-time was. The PCR guess put Iron
Man's looping menu 0.6 s early at every loop (a clip's PCR runs further ahead of
its pictures at its end than at its start), and ~20 frames came too late. There
the continuity counters are made to run on too: FFmpeg takes their jump for a lost
packet and drops the frame under way, which at a seamless join is the old clip's
last, whole. libbluray queues the new play item's event while it reads the new
clip's first block, so the feeder handles a read's events before its data.

**Jumps.** On a playlist change, a seek or a discontinuity, the feeder puts a
*break* in the stream. kbdec turns it into a clean end of the old clip: it drops
the half-read last packets (a cut-off video packet carries no length, so nothing
else would catch it), flushes the demuxer, and tells the video thread to drain and
reset its decoder. Without that, the first frames after a jump came out garbled.

**The audio clock is the master.** The audio thread knows which sample the device
is playing, and from that the presentation time of what's audible now. Each frame
is shown when the clock reaches its timestamp. Frames more than 100 ms late are
dropped, unless nothing has been shown for 250 ms. Without audio playing (a still,
a silent clip), a wall clock takes over, and re-anchors on jumps of more than 1 s
and after a still (0.5 s with no new picture).

At clip joins the audio timestamps gap or overlap a little; the queue fills small
gaps with silence and trims overlaps, so the clock keeps running at real speed.

**How far ahead to read.** The demux thread reads until 2 s of audio is queued,
so a slow disc read (the drive retrying, a bitrate peak) doesn't stall the picture:
0.3 s gave Project Hail Mary's UHD short stutters. Menus too: a jump within 1 s of
a key (a menu choice, the top menu) is taken as the key's doing and flushes what's
queued, as a skip does (below), so the choice shows at once however far ahead
reading runs. libbluray only stores the commands of the button pressed and runs them
at the next read, which waits for room in the queue; another key before then would
replace them. So the feeder runs them right after each key and mouse move, with a
read of no bytes (`run_commands` in `feeder.rs`). Not after a mouse move at a title's
end, still playing out: libbluray would go on to the next title. While paused, a
menu's jump shows its first picture, as a skip does. Some discs mux their audio further ahead of the video than that
(Moon's LPCM menu); there, the cap would starve the video decoder, and frames came
later and later. So while fewer than 8 video packets are waiting, the audio queue
may grow to 3 s.

At a title's end the feeder stops reading and only polls events until the picture
reaches the last frame read (or 5 s pass). libbluray moves on at the next read: it
runs the HDMV program on, or tells a BD-J app the playlist ended. Read straight on,
Moon's BD-J menu went up over the last 2 s of the Sony logo. A break sent at the end
makes the decoders give out the frames they hold.

**When the disc falls behind** anyway (the drive seeking to another clip, spinning
up, retrying), the next picture comes late. If it's over 20 ms overdue while the
feeder is inside a disc read, the play loop holds: audio pauses and the clock
stops, as on a standalone player rebuffering, instead of dropping the frames that
come late and skipping ahead. When a frame arrives the wall clock re-anchors on
it, and the audio, frozen a little ahead of the picture, resumes once the picture
catches up to it. A gap with no read under way is a still, not a stall.

**Skips** (Left/Right) seek with `bd_seek_time`. What's already queued would
otherwise play out for most of a second first, so a skip flushes, in two halves
(as GStreamer's flush-start and flush-stop). As the feeder jumps, it bumps a
*generation* number shared with the decoder: from then on older packets and frames
are dropped instead of shown, the play loop empties the audio queue, and the demux
thread drops what it reads until the stream reaches the skip's break, which carries
the new number. Waiting for the break alone wasn't enough: paused, nothing drains,
the demux thread sat waiting for room in the audio queue, and the break never got
through. Audio waiting for room when a flush comes is dropped. The audio device's own
~0.1 s from before the skip is cut too (`waveOutReset`): left to play, its clock,
seconds off, held the first new picture until the new audio came (~0.1 s). Now the
new picture runs on the wall clock and the audio joins it within about a frame.

Discs store video about a second ahead of the audio that plays with it, so the
first audio read after a seek belongs before the first new picture. Playing it
would leave the picture frozen behind the audio clock (up to 3.5 s on 4K discs).
So after a flush the audio queue holds: nothing plays until the first new frame,
then audio from before the picture on screen is dropped as it comes. Until the
audio catches up (a few hundred ms), the picture runs on the wall clock and the
audio joins it where it is. If no picture comes within 3 s, all of the audio
plays.

A new playlist's audio waits the same way, for its own reason: the playlist before
may have had no audio (a studio logo), and with nothing holding it back reading ran
seconds ahead on its video. Playing the new audio as it came put the picture that
far behind (Obsession 4K: 123 frames dropped, 3.3 s late). So the demux thread
counts playlists (`Audio::new_segment`) and stamps packets and frames with the
count; the old audio plays out, the new waits until a frame of its playlist is on
screen (`Audio::release`), and meanwhile the old picture plays out on the wall
clock. If nothing is shown for 0.5 s (a still, audio alone), it plays as it is.

The old playlist's audio can also run on past where the new picture starts (Angel's
Egg's intro: 0.5 s). So between playlists the clock steps aside: from the moment the
new audio is queued until it plays, both pictures go by the wall clock, which starts
afresh at the new playlist's first frame (the drive seeks to it, and its first
frames aren't late for that). Its release cuts what's left of the old audio, and
the new audio isn't trimmed or padded against the old one's end.

Within a playlist, audio gaps at clip joins are filled with silence (counted, not
written out) up to an hour, and overlaps trimmed up to 10 s: the rewriter keeps
timestamps continuous, so a long gap is picture without sound (Angel's Egg's intro
has 6 s), and anything longer a broken timestamp. Left unfilled, the clock jumped
to the next audio and the picture in between was dropped.

**Chapters** (PgUp/PgDn) seek with `bd_seek_chapter` and take the same path as a
skip. Both count from the picture on screen, not from where libbluray is reading
(~2 s ahead, so "next" just before a chapter starts skipped it). After each read the
feeder notes the newest video PTS twice: rewritten, on the decoder's clock, and placed
in the title through its play item (clip start, in-time). The shown frame's time is
then that title time minus how far the decoder's clock has still to go; the chapter
is the last whose start (from the playlist info) is at or before it.

**Tracks** (A, S) are switched with `bd_select_stream`, as the disc's own menus
would: libbluray then reports the new stream number, and the feeder follows it like
any other (the audio PID from the play item's stream table). The feeder keeps the
playlist's stream table, chapter starts and length, and answers each skip, jump or
switch with a line for the note top left.

The new PID reaches the demuxer in stream order, 2 s ahead of the picture, and the
new track's audio for those 2 s was demuxed and dropped while the old one played. So
kbdec keeps the last 4 s of every audio track's packets (compressed, a few MB). On
the user's switch the demux thread empties the audio queue and holds it, as on a
skip, and kbdec decodes the new track from that backlog before reading on. The play
loop lets it go from the picture on screen; the earlier part is dropped. The new
track is heard ~0.1 s after the key, in step, and the picture plays on throughout.
A change the disc makes (at a play item, from its menus) takes effect in stream
order, as it should.

**Pause** stops the sound device (`waveOutPause`) and freezes the audio clock, and
the play loop shows no new frames. libbluray has no pause: reading carries on until
the queues are full, and then everything waits on them. Carrying on restarts the
device where it stopped, so picture and sound pick up in step. A skip or chapter
jump while paused stays paused and shows where it went, as a standalone player
does: the skip's first new picture is shown at once, and its sound waits with it.
A disc's own Pause and Resume (a BD-J menu setting the rate to 0 and back, which
libbluray reports as `BD_EVENT_STILL` on and off) pause and carry on the same way.
libbluray also reports "off" as each playlist starts, so only a change counts.

## Menus and subtitles

**Subtitles (PG)** are decoded by the player, as the BD-ROM decoder model has it.
They're an elementary stream in the transport stream like the video, and each
display set's presentation composition segment (PCS) carries a PTS on the same
clock. kbdec hands the chosen PG stream's PES packets through with their
timestamps, which the rewriter has made continuous like the video's. `pgs.rs`
builds each display set (PCS, then WDS, PDS palettes, ODS run-length bitmaps, then
END) into a composition: objects, where they go, and the palette. The overlay shows
the newest composition whose PTS the picture on screen has reached, so subtitles go
up on their frame however far ahead reading runs, and stand still with the picture
when paused. After a jump the decoder waits for an epoch start or acquisition
point, the display sets that carry everything; the ones between only update what
came before. Objects flagged *forced* (signs, foreign dialogue) show with subtitles
off too. The palette is converted when the composition goes up, tone-mapped if the
picture under it is HDR.

libbluray draws the rest as it reads the disc, through two callbacks:

- **HDMV menus**, and text subtitles (TextST) if chosen, come as palette-coded
  run-length images (YUV overlay callback), for two planes: subtitles and menus
  (IG). Its PG drawing is ignored.
- **BD-J menus** come as ARGB pixel regions from the Java VM's threads (ARGB
  callback), on the menu plane.

`overlay.rs` keeps each plane's picture, and the window draws video, then
subtitles, then menus, all stretched over the video area by the GPU.

**When to show a menu change.** Reading runs ahead of the picture, so showing
graphics as soon as libbluray draws them puts menus up early (Suzume's menu
appeared over the intro's last seconds). Each flush is therefore queued with a due
time on the stream's (rewritten) clock and shown once the frame on screen reaches
it:

- Text subtitles carry their own presentation time from the disc, shifted by the
  offset of the clip whose video it falls among (the rewriter keeps the last few).
- A menu read from the stream gets its composition's time (the IG ICS segment's
  PTS, found by the rewriter).
- A menu preloaded from a sub-path (most discs: libbluray decodes it whole when the
  playlist opens) gets the time of the playlist's first frame.
- What libbluray draws in reply to a key press, its page effects and animations
  (timed on the wall clock), and all BD-J graphics show at once.

Waiting changes show anyway after the read-ahead plus 2 s (4 s by default), or when
frames stop (a still). A flush queues
only the area drawn since the one before, and due changes are applied in order, so
an animation keeps every step; past 64 MB waiting, the oldest shows early.

**Is a menu up?** The arrow keys go to the disc while a menu is on screen, and
control volume and skips otherwise. "On screen" means the menu plane has any
visible pixel. BD-J clears by drawing transparent pixels, so a flush that leaves
everything transparent counts as empty.

## Disc navigation

The player starts libbluray's navigation (`bd_play`): First Play, then whatever the
disc does. Keys go to `bd_user_input`, the mouse to `bd_mouse_select`.

- **BD-J discs** need Java and libbluray's jars (built from the 1.5.1 sources, so
  they match the library). Before opening a disc the player picks the Java
  (`BLURAY_PLAYER_JAVA_HOME`, as libbluray checks it at open): `JAVA_HOME`'s if it's 8
  to 23, else the newest such in Program Files; with only newer ones it passes a
  path that can't load, so the film plays rather than BD-J failing (Java 24 removed
  the SecurityManager libbluray 1.5.1 needs). If the menus can't run (no Java, or a
  disc without menu support), the player plays the longest title instead: libbluray's "relevant
  titles" list leaves out looping menu backgrounds, so the longest is the film.
- **Audio track.** The disc's menus set a stream number; the feeder looks up its PID
  in the current playlist's stream table (read once per playlist; reading it can
  make the drive seek) and passes it down the stream, so the switch lands at the
  right byte. A TrueHD track's PID also carries its AC-3 core, which FFmpeg makes a
  stream of its own; kbdec plays the TrueHD and leaves the core.
- **Subtitles.** libbluray follows the menus' choice and on/off (PSR2) and reports
  them; the feeder looks up the stream's PID and passes it down the stream like the
  audio's. On/off applies at once.

## Video

kbdec opens FFmpeg's video decoder with a D3D11VA hardware device. Frames are copied
back to memory as NV12 (8-bit) or P010 (10-bit). When the GPU can't decode a
stream, FFmpeg falls back to software, using slice threads. (Frame threads hold a
frame per thread, about 0.7 s on 16 cores, and those came out too late at the end
of a clip.) For 4K it adds frame threads, as slices alone can't keep up.

Discs change codec between clips (Moon: MPEG-2 menus and warnings, H.264 film).
Every video packet carries a shared reference to its codec's parameters to the video
thread, which reopens its decoder when they change, in order with everything else.
Not just the first packet of a new codec: a skip drops the packets from before it,
and on Iron Man, pressing Enter as the language menu appeared dropped that one, so
the VC-1 decoder went on decoding the MPEG-2 clip after it. The new codec's
parameters leave out the extradata FFmpeg keeps from the first codec.

VC-1 (Iron Man's first clip, and many 2006-2009 discs) only opens with its sequence
header and entry point as extradata. Probing takes them from the first clip's packets
(FFmpeg's extract_extradata filter); for a later clip, kbdec holds the new decoder back
and runs the clip's packets through that filter itself, opening the decoder at the
first one carrying them: a Blu-ray sends them before every keyframe. A video decoder
that won't open skips the picture, with the sound playing on, rather than stopping
playback.

SD discs (720x480 and 720x576) store their pictures in non-square pixels: 10:11 wide
for 4:3, 40:33 for 16:9, by the stream's sample aspect ratio. The picture is placed
at its shown width (720x480 16:9 is 873x480); menus and mouse positions follow it.

Interlaced video (1080i, and SD such as Initial D's DVD-era episodes) is coded as
two fields per frame, taken 1/59.94 s apart; shown as frames, anything moving
combs. From the first frame marked interlaced until the next flush, kbdec runs the
frames through FFmpeg's bwdif (`mode=send_field`, `deint=interlaced`): each field
becomes a picture of its own, 59.94 a second, its missing lines filled from the
fields before and after where the picture moves and woven where it stands still.
Frames marked progressive pass through unchanged. The filters take planar formats
only, so the GPU's NV12 and P010 are split into yuv420p and yuv420p10 first. The
info panel still says how the frame was coded.

Film carried as 3:2 fields (telecined: 24 frames in 60 fields) would keep its
cadence that way. idet watches the same frames: in telecined film two frames of
every five repeat a field, in video none do. With 8 or more of the last 30 repeating,
the graph becomes fieldmatch (pairs each frame's fields back up), bwdif for what's
still combed, and decimate (drops the repeated frame of each five): 23.976 film
frames. With 2 or fewer it goes back to bwdif alone. The old graph is drained
before the new one takes over, so no frame is lost at the switch.

The playback thread uploads each frame's planes as 8- or 16-bit textures. A small
shader (GLSL 1.10, OpenGL 2.0) turns them into RGB:

- the frame's matrix (BT.601, BT.709 or BT.2020), limited range at its bit depth
  (8-bit levels are off by up to 0.3% for 10-bit, which HDR's steep curve turns
  into a visible tint),
- chroma placed where the stream says it was sampled (FFmpeg's chroma location;
  unspecified is MPEG's, co-sited with even luma columns),
- for HDR10 (PQ), tone mapping for an SDR screen:
  1. decode PQ to light, in units of SDR white (203 nits);
  2. convert BT.2020 to BT.709 colours;
  3. bring the video's peak down to white with ITU-R BT.2390's EETF, on the
     brightest channel (to keep hues): darker parts as they are, then a bend in PQ's
     steps, so highlights between the knee and the peak stay apart;
  4. encode with the gamma SDR Blu-ray uses (1/2.4).

  The peak is HDR10+'s for the scene (ST 2094-40 `maxscl`, window 0, per frame in
  the HEVC stream), else the film's MaxCLL or its mastering screen's peak (HDR10's
  static SEI), else 1000 nits. kbdec hands these on with each frame. A linear roll-off
  above 70% of white, as before, left everything past ~400 nits a few 8-bit steps:
  the Universal logo's metal letters showed the encoder's blocks as flat white.
  Menus and subtitles keep that simpler roll-off (overlay.rs), so their white,
  which BT.2390 would dim to make room for highlights, stays white.

- each plane scaled in the shader from 6x6 texels, as mpv does by default:
  Spline36 when enlarging; Hermite stretched to the texel spacing on screen when
  shrinking, from the mipmap level that leaves 1-2 texels a pixel (GL clamped to
  that level with MIN/MAX_LOD, sampled nearest). The mipmaps are made only for a
  picture shown under half size, and on the GPU with glGenerateMipmap (GL 3.0) where
  the driver has it: GL_GENERATE_MIPMAP took 33 ms a 1080p frame on one PC, more
  than a frame's time, and kept remaking them once it had. Bilinear, used before,
  looked soft enlarging 1080p to 1440p;
- an ordered dither (16x16 Bayer) to the screen's 8 bits, so gradients don't band.

Menus and subtitles are bilinear, mipmapped when shrinking. HDMV palettes over
HDR video are PQ/BT.2020 and tone-mapped on the CPU as the shader does the video
(`bgra` in overlay.rs), so its white matches the film's; the feeder tells the
overlay whether the current play item's video is HDR.

The info panel (I) shows what kbdec reports per frame and audio packet (codec,
profile, chroma location, channels, rate), the video and audio PID's bitrates from
its byte counts, the disc's name for the track, how the picture is scaled, and
the A/V sync in seconds: the median of how far behind the audio clock the last ~24
frames went up, positive when the video is after the audio (within one screen
refresh, ~0.016, is in sync).

## Audio

FFmpeg decodes, and swresample mixes everything to 48 kHz 16-bit in one layout for
the whole run: stereo, 5.1 or 7.1, as `audio_channels` says, else as many as Windows
mixes the output to (its speaker setup, the shared-mode mix format through WASAPI,
`audio::output`). A layout Windows won't take falls back to stereo; one wider than
the speakers is mixed down by Windows. A fixed layout keeps the device open across
tracks and playlists of different channels, so the clock never restarts. The
audio thread feeds waveOut 20 ms buffers, up to 120 ms ahead, and reads back the
device position. The volume (0-150%) is a gain on the samples, as waveOut can't go
above 100%.

A menu's button sounds (disc sound effects, from `sound.bdmv`) come as
`SOUND_EFFECT` events. The feeder fetches the samples with `bd_get_sound_effect`
(48 kHz, as our output) and passes them on to `Audio`, which plays them through a
second waveOut stream on the same device: Windows mixes them over the film's audio,
they play while the film is paused, and they never touch its clock.

## Drives and disc errors

- **Finding a disc** (`src/drive.rs`, `wait_for_disc` and `Seen` in `main.rs`): the optical drives are
  the letters `GetDriveTypeW` calls CD-ROM. Each is sent TEST UNIT READY through SCSI
  pass-through, a read-only query; its sense data says no disc, tray open, or
  loading. A ready drive has a Blu-ray if it has `BDMV\index.bdmv`; its volume label
  names the disc. One drive: a Blu-ray plays at once, anything else is a message.
  Two or more: a list (`Renderer::set_choices`), refreshed every second, picked by
  arrows and Enter or the mouse. A look at two drives takes about 15 ms. Hover only
  counts real moves: Windows also sends a mouse move when the window changes
  under a still pointer.
- **Opening** checks libbluray's disc info: an encrypted disc with no AACS library
  (none found, or one found that won't load: two different messages), or one that
  fails (its error code), is an error on screen; BD-J menus without Java are
  a note for 8 s while the main film plays.
- **Losing the disc:** on an eject or a bad patch, libbluray skips the failed 6 KB
  unit and reads on, so an ejected disc would just skip unit by unit. The feeder
  stops once reads have failed for 3 s with no data between; the decoder then runs
  dry, and the player goes back to waiting. A disc that failed isn't retried until
  it leaves the drive (or another one is ready).
- **Reopening** in the same process: libbluray reuses the running Java VM for the
  next disc, its native methods registered once.

## The window

- Drawing: OpenGL through opengl32.dll, with vsync. Shaders come from the driver
  (`wglGetProcAddress`); without OpenGL 2.0 the player says so and exits.
- Startup: the window opens at once and shows a spinner (an arc, turned by GL) until there's a picture or menu graphics.
- The player's own graphics (`src/ui.rs`): the status card (no disc, tray open,
  opening, an encrypted disc, Java missing, a disc that stopped reading) under the middle,
  the note top left, the info panel top right, the drive list and the log. Each is
  drawn on the CPU into a premultiplied bitmap: plain dark panels with a slight
  corner, text from GDI (Segoe UI, Consolas for the log, grayscale anti-aliasing
  into a DIB), and no icons but the spinner, stroked from an SVG path. The window's icon is the exe's (`assets/kbluray.ico`, which `build.rs` writes
  into a .res with the version info, no resource compiler needed). window.rs keeps one texture per
  panel and redraws it only when what it shows or the window's size changes, so a
  frame costs one quad each.
- Closing hides the window at once; the rest shuts down behind it, back to front
  (audio, decoder, feeder, then the disc is closed).
- Fullscreen: borderless, on the window's monitor (`F`/`F11`, handled on the
  window thread).
- The cursor hides after 1.5 s without a real move during a film. Moves of 12 px or
  less from the last real move don't count, so desk nudges and sensor jitter don't
  bring it back.
- While frames are coming, the player holds `SetThreadExecutionState` (display and
  system required), so the screen and PC don't sleep; 10 s after the picture stops,
  they may again.
- Errors about the disc show in the window and the player waits for another disc;
  the few that stop the player (no OpenGL, the jars can't be unpacked) show in a
  message box: it lets go of the terminal's console at the start (`leave_console`).
  A console blocked playback whenever text in it was selected, which showed up as a
  hang.
- The log view (L): at startup, before anything else, stdout and stderr are swapped
  for pipes (`src/log.rs`), so ours and every library's output (FFmpeg, libbluray,
  the AACS library, Java) passes through. The player's own lines go to stderr: started from
  Explorer, stdout's slot in STARTUPINFO holds the monitor to open on (flag 0x400),
  and GetStdHandle then never returns stdout, our pipe included, so its lines were
  lost. A thread per pipe keeps the last 1000 lines and
  passes everything on to the old handles (files, when redirected) and, a whole
  line at a time, to `%LOCALAPPDATA%\KBluRay\kbluray.log` (`kbluray-2.log`
  and on while other windows hold the ones before, through a
  `Local\KBluRay-log-N` mutex). The window
  draws the lines that fit over a darkened picture (the wheel scrolls back;
  its text is drawn again at most 4 times a second, which keeps a busy log from
  costing frames). At exit the pipes are
  drained, so a redirected log keeps its last lines.

## Building the native libraries

`scripts/build-deps.sh` (run through `build-deps.cmd`, which sets up MSVC) builds
everything with MSVC as static libraries, against the static C runtime (`/MT`), so
the exe needs nothing beyond Windows:

- **FFmpeg:** `--disable-everything`, then only the demuxer, parsers, decoders and
  hwaccels above.
- **libbluray:** meson. FreeType built in statically from Meson's WrapDB (BD-J menus
  that draw text in the disc's fonts need it); no fontconfig or libxml2. First three
  upstream fixes made after 1.5.1 (`scripts/libbluray-upstream.patch`): a clip is not read
  on past its play item's end once the stream clock is there (a 5 s card on a long clip
  waited minutes); a disc app listed as "present" isn't started until another app starts
  it (a launcher that checks it's not loaded yet left a black screen); and a JAR whose
  signature Java can't verify is used unsigned (else the menu showed only its
  background). Then five of our own
  changes to its C source: the clips' streams are read unbuffered
  (`scripts/libbluray-uncached.patch`); a region-free setting, where the first HDMV
  compare of PSR20 with a number (or, when PSR20 is first moved into a GPR, that
  GPR's first compare) sets PSR20 to the region it names
  (`scripts/libbluray-region.patch`); a stream unit whose packets aren't all
  in sync is read again, twice at most (`scripts/libbluray-reread.patch`; one bad
  read on Horimiya Disc 2 showed a second of broken picture); and BD-J hears of a
  playlist mark (and an entry mark's chapter) when the picture on screen reaches
  it, which the feeder reports through `bd_set_presented_time`, not when the read
  does, seconds earlier (`scripts/libbluray-marks.patch`; Iron Man's Hall of Armor
  drew its selection over the intro; at a still, once all that was read has played,
  the rest go: Deadpool's one-frame still never counted as shown); and a stream unit with its copy permission bits
  clear skips the AACS library, as libaacs skips it itself
  (`scripts/libbluray-clear-units.patch`; libmmbd garbled The Odyssey's clear BD-J
  menu clips, writing past each unit over libbluray's state, and the player
  crashed). Its BD-J Java gets a missing `break` in
  `StreamInfo.getVideoSize()` (a sed line in `build-deps.sh`); calls into a disc app
  being destroyed no longer wait for it (`scripts/libbluray-bdj.patch`), which
  deadlocked two apps for seconds at a title change (the loader waits for those
  calls, up to 1 s, before it starts the next title's apps); and
  (`scripts/libbluray-rate.patch`) a disc app's media clock stops at rate 0 and
  goes on from where it stopped, not from the last seek.
- **What a player tells libbluray:** as a hardware player does, the feeder reports
  the picture on screen (`bd_set_scr` with its clip timestamp, so the disc's
  presentation time, PSR 8, is the picture's and not the read's; and
  `bd_set_presented_time` for marks), and the user's pause and play go to the disc
  as rate changes (`bd_set_rate`). A BD-J disc may then show its own playback bar;
  paused, the pause key plays on over it.
- **BD-J jars:** compiled from libbluray's Java sources with the JDK's own `javac`
  and `jar` (no Ant), at the class-file level libbluray's meson picks. The
  `java.awt` and `sun` classes go in a separate jar that libbluray patches into
  `java.desktop`.
- **kbdec:** one `cl` call and `lib`.

## Why it's built this way

- **Not VLC or mpv.** The point is a light player that owns its playback; libmpv
  or a full FFmpeg would be several times the size. The exe is about 8 MB, most of it
  FFmpeg and libbluray.
- **No Rust crates.** The Windows calls it needs are few and stable, declared by
  hand where they're used.
- **OpenGL, not Direct3D.** It's in every Windows install and needs a few dozen
  calls for this. The cost: decoded frames make a round trip GPU → memory → GPU.
  At 4K that's ~600 MB/s, which a modern PC handles easily.
- **PG subtitles are decoded by the player** (`pgs.rs`), not libbluray: libbluray
  decodes them as the disc is read, seconds ahead of the picture, and its overlay
  calls then had to be timed back onto the picture with whole-plane copies and a
  timeout; with the 2 s read-ahead they went up 0.9 s early. From the stream, they
  carry the video's own clock. FFmpeg's PGS decoder isn't used: it converts the
  palette to RGB, and HDR needs the original Y'CbCr.
- **Reading 2 s ahead, menus included**, rides out slow disc reads. Key-caused
  jumps flush the queue, so menus stay responsive. Graphics timing makes up for the
  read lead; the starving-video exception covers the discs where 2 s is too little.
