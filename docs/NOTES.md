# Notes: discs, limits, to-do, debugging

## What real discs taught us

Each of these broke something, and the fix is in the code. Worth knowing before
changing the parts involved.

**Suzume (Blu-ray, HDMV menus)**
- The menu playlist is one 60 s clip repeated 251 times, so timestamps jump back
  every minute. That's why there's a timestamp rewriter.
- The menu is preloaded from a sub-path, so the stream holds no menu timestamps:
  menus are timed by the playlist's first frame.
- The menu has an idle timeout: with no input for a while, it goes back to its first
  page. That's the disc, not the player.

**Project Hail Mary (Blu-ray, BD-J menus)**
- First Play is HDMV but jumps to a BD-J top menu. Without Java, libbluray can't
  start any title ("no valid title selected") and the window stayed black. That's
  why the player falls back to the longest title when the menus can't run.
- Its menu text is images, so it doesn't need FreeType.

**Project Hail Mary (UHD, HDR10, BD-J)**
- HEVC 10-bit 4K: needs GPU decoding (software lagged and starved the audio) and
  10-bit drawing (frames were skipped before, leaving only the spinner).
- Subtitles on PIDs `0x12A0` and up, which libbluray 1.5.0 ignored: patched in the
  build at first; the player decodes PG itself now (`pgs.rs`), on whatever PID the
  stream table names, so the patch went.
- Subtitles came out grey: HDMV graphics over HDR video are coded in PQ/BT.2020
  like it (white at ~203 nits), and were converted as SDR. They're tone-mapped
  like the video now.
- Mixed aspect ratio: the film's black bars change between shots.
- Three short stutters a few seconds apart mid-film, most likely slow disc reads
  that reading only 0.3 s ahead didn't cover (that run left no log). The film now
  reads 2 s ahead.
- Its subtitles are stored ~0.9 s ahead of their picture. Drawn by libbluray as the
  disc was read, with the 2 s read-ahead they waited ~2.9 s for their frame, past the
  overlay's 2 s timeout, and all went up 0.9 s early. PG is decoded from the stream
  by the player now (see ARCHITECTURE).

**Obsession (UHD, BD-J)**
- Esc (pop-up) and M (top menu) did nothing during the film: libbluray 1.5.0's
  Java `StreamInfo.getVideoSize()` falls through its 2160p case and reports no
  size, and the disc's app threw on it (`"vd" is null` in stderr). Patched in the
  build (the BD-J jars).

**Inglourious Basterds (UHD, HDR10+, BD-J)**
- HDR10+ in every clip (clip info's HDR10+ flag), no Dolby Vision layer. Read per
  frame on the GPU too: the Universal logo's scenes peak at 1799 and 5718 nits.
- The logo's metal letters (1000-3000 nits) showed blocky flat white: the old
  roll-off left everything past ~400 nits one or two 8-bit steps. With BT.2390 from
  the scene's peak they're smooth gradients.
- No title in libbluray's disc info (built without libxml2): its disc_data folder
  is named from `BDMV\META\DL\bdmt_eng.xml`'s `<di:name>`.
- Its first run after kbdec.dll was rebuilt took 13.7 s to open the window and BD-J
  stalled ("Callback timeout"); the next runs started in ~1 s (likely the new DLL
  being scanned once).
- That scan is Smart App Control (on, enforcing, on the test PC): each unsigned DLL it
  hasn't seen is checked with Microsoft first, up to 10 s each, one after another.
  The 1.0.0 release build's first run stalled 20.5 s at "starting the decoder";
  kbdec then loaded on its own thread while the disc opened, so the wait overlapped
  libbluray's and the window kept reacting. Loading all DLLs from helper processes
  at once cut it to 9 s, but one try hung all of them for over 90 s, so that was
  dropped. Never-seen variants (a byte appended) were then blocked outright
  ("An Application Control policy has blocked this file", now in the load error).
  Signing the exe and DLLs is the real way past it. Since then the libraries are
  linked into the exe statically: one file to check, and to sign.
- Language select → main menu took 7.6 s, with "Callback timeout" and
  "waitForShutdown timeout" errors; closing took ~7 s. Two disc apps deadlocked:
  the one being destroyed made a call into the other, which waited in it for the
  title change that only comes once the first is gone. libbluray's 1 s and 5 s
  timeouts broke it. `scripts/libbluray-bdj.patch` lets a call that returns nothing,
  from an app being destroyed, run without waiting, and ends calls into that app
  as it's destroyed: now 1.6 s to the menu and ~2 s to close, no timeouts. Such a
  call still ends before the next title's apps start (see The Odyssey).
- Its extras (e.g. "Hi Sally", playlist 312) are 1080p H.264 that names no colours.
  The demuxer kept the HEVC film's (PQ, BT.2020), so they were tone-mapped as HDR;
  kbdec now clears colours on a codec change, as it does the extradata.
- Its intro clips ban the menu call ("UO menu call masked"). `force_menu=yes` sets
  libbluray's UO restriction level to 0, and M then opens the top menu there.
- Its menus ignore the mouse: moves and clicks reach its Java (`bdj_process_event(MOUSE,...)`,
  right coordinates on the 1920x1080 plane; `VK_KEY` 17 for a click), but none of
  the 1363 classes in its four jars names `MouseListener` or `MouseEvent`, only `KeyListener`.
  BD-J menus are written for a remote, so the player sends them no mouse and hides
  the cursor over them, as `mouse_menus=no` does for HDMV ones.

**Angel's Egg (UHD, HDR10, HDMV menus)**
- Video peaks over 100 Mb/s; plays without drops on the GPU.
- Its main menu is SDR video, its pop-up menu sits over the HDR film: the same
  menu is coded in SDR there and in PQ here. Graphics follow the
  play item's video (`dynamic_range_type` in libbluray's clip info); tone-mapped,
  the pop-up's colours match the main menu's.
- Its intro's second clip has 6 s of picture before its audio starts: the player
  only filled audio gaps up to 2 s, so the clock jumped and 126 frames were dropped.
- The intro's audio runs 0.5 s past its picture, into where the menu starts, and
  the drive takes ~0.5 s to seek to the menu: both dropped the menu's first frames
  until the clock stepped aside between playlists (see ARCHITECTURE).

**Moon (Sony, 2009, BD-J)**
- MPEG-2 intro, warnings and menu; H.264 film. The video decoder has to be reopened
  when the codec changes, or the film froze on the last warning while its audio
  played.
- The menu's LPCM audio is muxed further ahead of its video than the read-ahead
  (0.3 s in menus then), which starved the video: the menu fell to a few fps. Fixed by letting audio queue
  up to 3 s while video is short of packets.
- Its mute button switches the menu's *button sounds* (disc sound effects), not the
  menu audio. Moving between buttons plays effect 0 (`[SOUND_EFFECT] effect ID 0`).
- Its BD-J app tries BD-Live (network). It used to fail only because libbluray's socket
  hook needs a Java internal that Java 13 removed (`SocksSocketImpl.<init>()`); on Java 8
  to 12 it would have gone online. Now network is off for disc apps, and it logs
  `denied ("java.net.NetPermission" "getCookieHandler")` and carries on. Harmless.

**Evangelion 1.11 (Funimation, region A, HDMV, 1080p H.264)**
- First Play checks the region (`ne PSR20, 1` → title 5, "This disc's region code is
  not compatible with your player"); libbluray said region B. Now the region
  is Windows' country's by default (B here, in Norway); `region=any` (`scripts/libbluray-region.patch`) has the first HDMV
  compare of PSR20 with a number set PSR20 to the region it names.
- Monster Box 1 (region A, HDMV) checks in steps: `move r0, PSR20; and r0, 255;
  ne r0, 1` → title 1, its region warning. The compare is on a GPR, so `region=any`
  missed it. Now a move of PSR20 into a GPR looks ahead in its movie object for that
  GPR's first compare with a number and sets PSR20 from it.
- Its menu's background is a 1 s clip (two video packets), then an infinite still. The
  demuxer hands over a packet only once the next starts, and the decoder keeps its
  last picture, so after M during the trailers the menu sat on the trailer's frame.
  A still now sends a break (as a title's end does): both give up what they hold.
- Switching audio after chapter jumps dropped frames, then froze the picture. Two
  audio packets right after a jump carry times 517 s ahead; at the head of kbdec's
  audio backlog they kept everything behind them (20 s), and a switch replayed it
  all. The backlog now keeps only packets within 4 s either side of the newest.
- With `menus=no` the window stayed black after the film ended, with nothing to say
  so (its last frames are black). Now "The film has ended." shows once the last
  picture has, until a skip back.

**Horimiya Disc 1 (anime TV set, HDMV, 1080p, 7 episodes)**
- Warning, top menu (Play All / Episodes / Setup), the episode page and the pop-up
  menu all work by keys. An episode plays as a chapter of playlist #8, the play-all
  of all 7 (46 chapters), which is the main title the player picks; after the last,
  the disc goes back to its top menu. Japanese and English audio switch cleanly, and
  English subtitles (signs too) show.
- Watched whole (all 7 episodes, over hours, with pauses): no frame dropped. Reads
  of up to 2.7 s every few minutes (the drive, see below) were all covered by the
  read-ahead; the picture waited for the disc twice (0.5 s). Taking the disc out in
  the menu: "Error reading ... 21" (not ready) for 3 s, then the player stopped and
  opened Disc 2 once it was in.
- Disc 2, once: a read gave bad data (packets out of sync), and a
  second of H.264 decoded without its reference pictures (seen on screen). Seeking
  back read it cleanly, so a passing read fault, not the disc.
  libbluray only checks a unit's first 4 sync bytes; `scripts/libbluray-reread.patch`
  checks all 32 and reads a bad unit again (twice at most). Tried by spoiling one
  unit in a test build: read again, no glitch. The real fault hasn't come back yet.

**The drive (LG BU40N over USB)**
- Once got stuck reporting "no media" with a disc in. Popping the tray fixed it.
- Reading used to pause for ~2.5 s now and then, picture and sound together: the
  disc spinning back up. libbluray reads the stream files through Windows' file
  cache, so anything played before (menu loops, logos, a film's start) comes from
  memory, the drive gets no requests and spins down, and the first new read waits
  for it (Obsession's menu: 40 s from the cache, then a 2.4 s read; Oppenheimer: a
  menu loop played before, and the film 4.5 minutes in, 3.2 s). Our libbluray build
  now reads disc files unbuffered (`scripts/libbluray-uncached.patch`), so the drive
  is read the whole time something plays, as on a standalone player. The cost: a
  switch to another clip waits for the drive's seek (~0.4 s; 28 frames dropped in
  Oppenheimer's menu when menus read only 0.3 s ahead). Menus read 2 s ahead now,
  and a seek the read-ahead doesn't cover holds the picture instead of dropping
  frames. Only the `.m2ts` streams are read unbuffered: the playlists and clip info
  a menu page change re-reads stay cached (Suzume's chapter pages took 0.8-0.9 s
  each from the disc). Its power timers (MODE SENSE page 0x1A): idle
  after 10 s, standby after 32 s, and not changeable. Its reported power state
  (GET EVENT STATUS NOTIFICATION) is no help: it said "standby" through minutes of
  smooth playback. Each read over 0.5 s gets a `[DISC]` log line.
- After the player closed, the disc spun on for about 10 s (its idle timer): the
  player now sends it START STOP UNIT (stop, no eject) on the way out.
- Its state comes from TEST UNIT READY's sense data: `3A/02` tray open, `3A/01` no
  disc, `04/xx` becoming ready, `06/28` disc just changed. After our stop it says
  `04/02` (needs a start); reads start it again, so that counts as ready.

**The Odyssey (Blu-ray, BD-J menus, AACS through libmmbd)**
- The menu's loading screen, then the player closed with no message, every time; with
  `menus=no` the film played fine. Windows logged an access violation in
  `bd_mutex_lock`, then heap corruption (0xc0000374), then a crash inside Java: the
  damage was done earlier, by something else.
- With page heap on for `kbluray.exe` (GlobalFlag `0x02000000`, PageHeapFlags `0x3`
  under Image File Execution Options), the bad write itself stopped the player:
  `bd_read_ext`, libbluray handing a unit to libmmbd, and libmmbd copying past it.
  The unit is `int_buf`, inside the `BLURAY` struct, so the write ran over the
  fields behind it, the event queue among them.
- Measured with a buffer of its own and a filled room behind it: libmmbd wrote
  59,646 bytes past each unit that came back with packets out of sync (`READ_ERROR`),
  and asking again never helped. Those units were all clear: copy permission bits 0,
  every packet in sync before the library touched them. libaacs leaves such a unit
  alone; libmmbd decrypted it anyway, into garbage. The menu clips are clear, the
  film isn't, so only the menu broke.
- `scripts/libbluray-clear-units.patch` hands the library only units with those bits
  set. The menu's intro then played at 24 fps with no read errors.
- The Top Menu after the intro (playlist 149) then stayed black: the menu app's
  player was null when its prefetch timer fired (`NullPointerException` in its own
  code). At the title change the title-bound app, destroyed, tells the menu app
  "title ended" over IXC (the menu closes its player), and the new one, started,
  says "title started" (the menu makes a new player). Our `libbluray-bdj.patch`
  ran the first call without waiting (see Inglourious Basterds), so it landed after the second
  and closed the new player. The loader now waits up to 1 s for such calls after it
  writes the new title, before it starts the new title's apps: the Top Menu plays.

**Deadpool (Blu-ray, BD-J, AACS and BD+ through libmmbd)**
- Stopped at once: "the AACS library found wouldn't load". With BD+ through libmmbd,
  libbluray asks for the AACS library from libmmbd's place in its list, and our
  "LIBAACS_PATH: that library or none" line stopped before trying any. A second
  line in `build-deps.sh` starts such a request at `LIBAACS_PATH` too.
- Then a black screen: the startup app (`StartupXlet`, 88888.jar) moves on once it
  has heard of both marks of playlist 12 (`playlist.autostart.mark.count`). Mark 1
  is at the start of play item 1, a single frame held as an infinite still, and
  `libbluray-marks.patch` holds a mark until the picture on screen reaches it. That
  frame never became the picture on screen (the last one shown was item 0's final
  frame, one frame short), so the mark waited forever. At a still, with all that was
  read played and the picture unchanged for 0.5 s, the feeder now lets what's held
  go. The resume prompt and main menu then come up.
- 1.0.0 to 1.0.2 stop at the AACS error above, so there's no earlier build to compare.

**Iron Man (Blu-ray, BD-J menus), played from a folder on an SSD**
- From an SSD, reading runs seconds ahead of the picture in a few milliseconds, where
  a disc's seeks used to cover for the timing. Dropped frames and rushed menus
  came from four places:
  - A jump made by a key flushed the audio when the play loop got to it, by which
    time the new playlist's audio was already queued: its first 2 s went. Audio is
    tagged with the skip it was read after, and the flush drops only older audio.
  - Held after a skip, the audio queue dropped its oldest beyond 3 s, while the
    video queue reads 5 s ahead: a menu seek's first 2 s of audio went. Held, it
    now goes as far as the video's.
  - A still menu let a new playlist's audio play before its picture ("no picture
    coming"), and a title's end didn't wait for its pictures (the shown time of a
    still counted as "played to the end"). Both wait now while the video decoder,
    restarted after a jump, has packets, and the end wait follows the picture on
    screen.
  - Playlist 806 is three warning cards, single pictures 5 s apart with no sound.
    The wall clock took a gap over 1 s for a jump in the timestamps and showed them
    at once; stills up to 30 s apart wait their time now.

  - Extras > Hall of Armor showed the selected suit (orange frame) and EXIT over
    the intro's last second, or the whole intro with cache=10. The menu draws them
    on playlist 300's mark 1 (10.4 s in), which libbluray sent to BD-J when the
    read got there, about the read-ahead before the picture. BD-J also turns an
    entry mark's chapter event into "mark reached". scripts/libbluray-marks.patch
    holds both until the feeder reports the picture there (bd_set_presented_time);
    a jump, playlist end or close sends what's held at once, as before.
  - Paused, the disc never heard of it. Told now (bd_set_rate), it shows its own
    playback bar (the red timeline), which counts as a menu: the pause key plays on
    over it while paused.

## Known limits

- **Disc sound effects** (button sounds) play through a second stream on the same
  device, also while the film is paused; a new one cuts off the one before.
- **HDR is tone-mapped to SDR.** True HDR output would need a Direct3D swap chain
  with HDR10 metadata instead of OpenGL.
- **Telecined film on interlaced discs** (24p film carried as 3:2 fields, as on
  Initial D's SD episodes) is told from video by its repeated fields (idet) and put
  back together as its 23.976 film frames (fieldmatch, decimate); the first second
  or so of each clip, before that's clear, is deinterlaced as video.
- **HDMV menus and subtitles over SDR video** use the BT.601 formula, even on HD
  discs whose graphics may be BT.709 (slightly off colours, not seen so far).
  **BD-J graphics** over HDR video are taken as PQ-coded BT.2020, as UHD discs
  author them (Project Hail Mary's menu buttons came out grey before), and over SDR
  video as SDR, which a disc with SDR art for an HDR film would get wrong.
- **SDR video in BT.2020** (some UHD discs) has its colours converted to BT.709,
  by its primaries (by its matrix where they're unspecified). Its menus and
  subtitles aren't converted. No such disc tried.
- **Not supported:** 3D, picture-in-picture (secondary video), secondary audio.
- **Dolby Vision** discs play their HDR10 base layer.
- **HDR10+** uses each scene's peak only (not its percentiles or the disc's own
  Bezier curve for a target screen), and scene cuts change the curve at once,
  as HDR10+ means.
- **BT.2390 tone mapping** keeps mid-tones but dims what's near white to leave room
  for highlights: SDR white (203 nits) comes out at ~230/255 from a 1000-nit peak,
  ~206 from a 5700-nit one (243 before). hdr_white= lower makes it all brighter.
- **disc_data folders** are named by the disc's `bdmt_eng.xml` title and ID; discs
  with no title get their ID alone, images their UDF label.
- **Graphics planes take the size libbluray opens them at** (its INIT: the video's,
  1280x720 on a 720p disc; 1920x1080 on UHD too), and mouse positions map onto the
  menu plane's. PG subtitles use the size their composition gives. Only 1080p
  discs have been tried.
- **Text subtitles (TextST)** are still drawn by libbluray as the disc is read, so
  with the 2 s read-ahead they may go up early. Rare; no disc tried has them.
  Drawing them from the stream like PG would need their fonts (libbluray uses
  FreeType).
- **Closing while the disc opens** (up to ~20 s) hides the window, but the
  process only quits once the open finishes, because that libbluray call can't be
  interrupted.
- **Several drives** get the list, even when only one holds a Blu-ray, unless
  `drive=auto` is set. A disc that failed shows "Couldn't be read" until it's out.
- **An ejected disc is noticed by its reads failing** for 3 s, so a disc so damaged
  that nothing reads for 3 s also stops playback. Ejecting while paused on a menu
  still image is noticed at the next read.
- **BD-J gain controls** (a menu muting or turning down the film's audio through
  Java's media controls) are dropped: libbluray 1.5.1 doesn't implement them. No
  disc tried so far uses them.

## To do

Shipping: GitHub releases from 1.0. Unsigned for now, so SmartScreen and Smart App
Control warn about or block it until it has a reputation; free open-source signing
(SignPath) once the project is public.

refresh_rate=match tried on a screen that has a 23/24 Hz mode (so far only
its rate choice is tested; this PC's screen has 60, 120, 144, 165 and 180); text subtitles drawn
from the stream; HDR output; 3D, picture-in-picture, secondary audio.

## Debugging

**Logs.** Press L in the player: the last lines of stdout and stderr, live, over
the picture; the mouse wheel scrolls back through the last 1000. The whole log of
the last run is in `%LOCALAPPDATA%\KBluRay\kbluray.log` (`kbluray-2.log` for a
second window open at the same time); copy it before starting the player again.
The player's own lines (stderr):
- `[TRANSITION]`, `[MENU]`, `[AUDIO_STREAM]`, `[PG_TEXTST]` and friends: libbluray
  events, as they happen.
- `[AUDIO] track on PID 0x1100`: the audio PID being played.
- `[INPUT] skip_forward`: each key, by its input.conf action name; `[INPUT] key
  0x51: nothing to do in a menu` for one that did nothing; `[INPUT] click at
  960,540` (in the video's pixels) and `[INPUT] window closed`.
- `[NOTE] Chapter 2/39   0:02:14 / 2:31:52`: what the player showed in answer
  (where a skip or chapter landed, the track picked, the volume).
- `[PLAYER] paused` / `playing`, with `(the disc asked)` when it was the disc.
- `[DISPLAY] fullscreen, 2560x1440` / `windowed`.
- `[JAVA] Java 17 at ...`: the Java BD-J menus will use (or that only a too-new
  one, or none, was found).
- `[AACS] C:\Windows\System32\libmmbd.dll`: the AACS library given to libbluray
  (`: not there` when it's missing); libbluray's `Using ... for AACS` follows when
  an encrypted disc loads it.
- `[OVERLAY] shown 0.9 s before its frame` / `... the oldest shows early`: menu or
  text-subtitle graphics that couldn't wait for their frame (the 4 s timeout, or the
  64 MB of changes waiting, ran out); `... the oldest is skipped`: PG subtitle
  changes past the queue of 256.
- `[PLAYER] stalled 1.2 s (uploading the frame 0.0 s, drawing 1.1 s)`: a turn of the
  playback loop took that long, so keys and the picture waited (`... starting the
  decoder`: opening kbdec and FFmpeg did). Nothing logged while the window still froze:
  the hold-up was outside the player's loop (the GPU driver, Windows).
- `[VIDEO] waited 0.8 s for the disc`: the picture held for a slow read (see
  ARCHITECTURE); holds under 0.2 s aren't logged.
- `[DISC] ...`: why the menus are skipped, if they are.
- `[DISC] a read took 3.4 s (41 s after the last)`: a slow disc read, most likely
  the drive spinning up; how far apart they come shows the pattern.
- `[DISC] reading has failed for 3 s: stopping` / `[DISC] libbluray stopped
  reading`: the disc was ejected or can't be read; the player waits for another.
- `[DISC] ...` (stderr): why a disc wouldn't open, as shown on screen.
- `[CONF] settings from ...`: which `kbluray.conf` was read; `[CONF] line N: ...`
  (stderr): a line in it that was ignored, and why.
- `[DRIVE] ...` (stderr): the drive didn't take the stop command at closing.
- Every 5 s:
  `[VIDEO] 23.98 fps shown, 0 dropped, 1920x1080 Nv12, audio clock, late median 7 ms max 15 ms`
  - **fps shown** should be the film's rate.
  - **dropped:** frames that came too late.
  - The size and layout of the frames: **Nv12/P010** = GPU-decoded,
    **I420/I420P10** = software. HDR adds **HDR**.
  - **audio/wall clock:** what frames are timed against.
  - **late:** how far behind the clock frames were when shown.
  - Frames arriving later and later with drops means the decoder isn't getting
    data or can't keep up. A window with low fps but no drops is a pause in
    reading.

stderr has FFmpeg's, libbluray's, the AACS library's and Java's messages. Most of the noise
is harmless (checked on the Oppenheimer UHD):
- **"PES packet size mismatch" / "Packet corrupt ... dropping it"** (FFmpeg) after
  jumps and title changes: the cut-off end of the old clip, dropped on purpose
  (`AVFMT_FLAG_DISCARD_CORRUPT`, and kbdec drops what's left at a jump).
- **"Could not find codec parameters for stream 2 (Subtitle: hdmv_pgs_subtitle ...):
  unspecified size"** (FFmpeg, once at the start): the 5 MB kbdec probes held no
  subtitle picture to take the size from (a studio logo, say). Nothing uses those
  parameters: pgs.rs reads the stream's packets itself.
- **"Residual encoded channels are present without core"** (FFmpeg, after a skip):
  the first DTS-HD packet after the jump, missing its start. Dropped.
- **"unknown palette id 0 (have 0 palettes)"** (libbluray, after a skip): libbluray's
  own PG decoder joined mid-epoch. Its PG plane isn't used (pgs.rs is).
- **"no timestamp for SPN 0 (got 0)"** (libbluray, at a title start): its lookup of
  the clip's first timestamp came up empty; playback starts fine anyway.
- **"WARNING: A terminally deprecated method in java.lang.System"**: libbluray
  installs a Java SecurityManager to sandbox the disc's apps, and Java 17 warns
  about it. Nothing turns that warning off. Java 24 removed SecurityManager
  altogether, and libbluray's BD-J fails to start on it ("Failed
  initializing SecurityManager", tried on Java 25): the player picks a Java of 23
  or older (see `[JAVA]` in the log), or plays the main film without menus.
- **"getProperty(user.dir): no context !"** with a stack: libbluray's sandbox noting
  a property read outside any disc app, while it sets up its cache. Diagnostic only.
- **"PrintStream.java:...println:1054: org.bluray.media.StreamNotAvailableException"**
  and a stack trace: the disc's own Java app (obfuscated names like `ku`, `kv`)
  asks for a subtitle stream the current playlist doesn't have (studio logos have
  none), catches the error and prints it. libbluray shows a disc app's printouts with
  that `PrintStream` prefix. A standalone player hides these.
- **"clearOverlay() ignored (overlay is visible)"**: libbluray keeping a menu's
  graphics up across a title change. Diagnostic only. Its kin "notifyChanged(): not
  visible" (a disc drawing into the hidden menu plane) is logged as info by our patch.
- **"UNIMPLEMENTED: setGraphicsConfiguration / setBackgroundConfiguration"**:
  libbluray stubs a disc calls as menus change. Nothing is missing on screen.
- **AccessControlException for `META-INF/services/...ZoneRulesProvider`** with a
  stack, when a disc saves its settings: Java's date code looks for time-zone
  plugins on the class path, which is the current folder when none is set, and
  libbluray's sandbox denies the disc app reading it. Java then uses its built-in
  zones; the save works. Setting another class path only moves the denial.
- **"Error creating BUDA storage ..."**: libbluray can't make the disc's BD-Live
  download folder (the disc's `disc_data\...\binding_unit`), though the folder is
  there after, and the disc writes into it; why is unclear. It only matters for
  downloaded content, which this player doesn't do. The disc's ordinary save
  storage (`persistent`) is created fine.
- **"Re-registering of platform native method"** (Java, at start): libbluray
  registers its native calls a second time. Harmless.

**libbluray's own trace.** `log=debug` in `kbluray.conf` turns on `0x2B840` (with
FFmpeg's detail). For other bits, set `BD_DEBUG_MASK` before starting; it wins over
`log=`. Useful bits:

| Bit | Traces |
|---|---|
| `0x40` | the player (stream selection, e.g. `_find_pg_stream`) |
| `0x800` | errors (the default) |
| `0x1000` | the HDMV menu VM |
| `0x2000` | BD-J |
| `0x8000` | menu graphics: pages, button choices, keys |
| `0x20000` | Java to native calls |

E.g. `0x22800` shows what a BD-J menu asks of libbluray.

**The AACS library** may write its own log; stderr then names the file.

**Testing without a person at the keyboard.** The window can be driven by posting
window messages to it (`WM_KEYDOWN` with the virtual-key codes, `WM_MOUSEMOVE` and
`WM_LBUTTONDOWN` with client coordinates, `WM_CLOSE`), and captured with
`PrintWindow(hwnd, hdc, 2)`, which includes the OpenGL picture. A system move
command (`WM_SYSCOMMAND`, `SC_MOVE`) holds the window in Windows' modal move loop,
which is how dragging was tested.
