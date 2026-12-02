# GROOVE: X-PAD drum pads and a clip sampler beside the deck

Status: **implemented** (`crates/app/src/groove/`). Tested on the desktop
(Windows) and in unit tests. Not yet run on an iPad.

The app is three pages, **LINK**, **X-PAD** and **SAMPLER**, switched from
a tab bar, in landscape. On a desktop, F1 (or F4) / F2 / F3 switch pages
and 1–4 play the pads.

## LINK

The players on the Pro DJ Link network, two at a time, laid out as an
all-in-one DJ system's screen lays out two decks (`linkview.rs`).

**Layout.**
- **Waveforms:** both decks' scrolling waveforms, stacked across the top
  on one real-time scale, so beats that line up are in phase. Each has
  its beat grid and active loop, its player number, MASTER, and its BPM.
- **Deck panels**, under the waveforms, side by side:
  - the player number;
  - title, artist and key;
  - PLAY / MASTER / SYNC / ON AIR and the device name;
  - TIME, REMAIN, BPM and pitch;
  - a **phase meter, type 2** as on the CDJ-3000: the master's beats on an
    orange line above the deck's own, moving past a white centre line, red
    on the first beat of a bar ("MASTER PLAYER" on the master);
  - the track's overview with the playhead.
- **Bottom bar:**
  - ZOOM − / + sets seconds across a waveform strip;
  - TRACK DATA is on or off;
  - a line on who is on the network.
- **Picking players:** tap a deck's number to show the next player in
  that slot.

**Where the data comes from (all Link, nothing from this app's player):**
- **Status packets:** the loaded track, tempo, pitch, beat number, flags,
  and the play state (LOOP when a player is looping).
- **The loop itself:**
  - A CDJ-3000's status carries the loop's start and end.
  - Older players (CDJ-2000nexus, NXS2, XDJs) don't. While one loops, its
    status beat number cycles (33, 34, 35, 36, 33 …), so the loop runs
    from the lowest of those beats to the one after the highest, on the
    track's grid. That is exact for loops on the beat grid.
  - A loop shorter than a beat shows the LOOP flag but no region.
  - The drawn playhead wraps round the loop.
- **Beat packets:** each player's beat timing (`LinkState::peer_beats`).
  These drive the phase meters and the playhead of players without
  position packets.
- **CDJ-3000 position packets:** the playhead, when a player sends them.
- **Players without position packets** (CDJ-2000nexus, NXS2, XDJs) are
  followed beat by beat (`BeatClock`):
  - Each beat packet moves the playhead on to the next beat, round the
    loop when looping.
  - Between beats it runs on at the player's pitch, but never past the end
    of the beat it is in. A player that stops sends no more beats, so it
    can't be drawn running on.
  - Paused or cued (from the status), it holds at once.
  - The status's beat number only corrects the count:
    - Stopped, it is taken at once (a CUE jumps there).
    - Playing, only once it has disagreed for 0.4 s, longer than a status
      takes to catch up. Off by one, only the count is fixed; further off
      is a jump (a hot cue, a search).
  - The first version took the status's beat number every frame. It
    trails the beat packets by up to a status interval, so the playhead
    was pulled back and forth by up to a beat, and ran on after a stop.
- **The players' databases** (`remotewave`): title, artist, key, length,
  beat grid, and the detail waveforms (colour, 3-band, or blue, whichever
  the player has).
  - They are asked once per track: metadata first (no cover: the page
    shows none), then the grid and waveforms.
  - One database session at a time per player. A player drops the first of
    two sessions from one player number, and both decks' tracks are often
    on one player's USB.
  - A player that never answers the 3-band / colour request (the
    request is newer than the CDJ-2000nexus) is not asked again: each
    unanswered request cost the session's 5 s timeout.
  - A failed fetch is tried again after 8 s.
  - **TRACK DATA OFF** stops these requests and the media reads below. The
    page then shows what the packets alone carry (tempo, pitch, flags,
    phase, live beat ticks).
- **The 3-band waveform for older players, from their media:**
  - Players older than the CDJ-3000 (CDJ-2000nexus, NXS2, XDJs) don't send
    the 3-band waveform. rekordbox 6 and 7 still write it onto the USB or
    SD they export, in a `.2EX` file beside each track's analysis.
  - Every player shares its media over NFS, as it does when another
    player loads from it. So for a track whose player sent no 3-band, the
    page reads the track's `.2EX` from that player's USB or SD
    (`remotewave::bands_from_media`).
  - It finds the file through the media's `export.pdb`. That is read once
    per stick and read again only when its size changes.
  - Then it reads the one file, a few tens of kB per track.
  - The player's own waveform shows until the 3-band arrives.
  - A stick exported by an older rekordbox has no `.2EX`, so the player's
    own waveform stays.
  - A player whose NFS doesn't answer is not asked again for two minutes.
  - These reads run one at a time, and don't hold up the next track's
    title or waveform.
- **An iPad with Wi-Fi on and the players on a wired adapter:**
  - A players' switch with no DHCP gives everything a link-local address
    (169.254.x.x). iOS sends traffic for those out of Wi-Fi, so the app's
    announces failed ("No route to host", "Host is down"). The players
    never learned of it and sent no status, and the page stayed empty
    while their broadcast beats still arrived.
  - So on Apple platforms the Link sender, the database sessions and the
    media reads are tied to the Link interface (`IP_BOUND_IF`,
    `prodj::route_to`) and leave from its address.
  - Announces also go straight to each player heard, as well as by
    broadcast.
  - With no player's status yet, the page says what it hears: which
    players, their beats, its own player number and address, and whether
    its broadcast fails.

**How the waveforms are drawn** (`wave.rs`):
- **Sharp on any screen:** one bar per physical pixel, drawn as GPU
  rectangles rather than anti-aliased lines.
- **Zoomed out,** where several waveform entries share a pixel, each band
  keeps its loudest, so kicks and snares stay sharp.
- **Zoomed in,** neighbouring entries are blended, so the outline is
  smooth rather than stepped.
- **No shimmer while scrolling:** each pixel column is tied to a fixed
  place in the track and just moves.
- **The player's own look,** from the richest data it sends:
  - **3-band** (CDJ-3000): nested layers, blue low, amber mid, white high,
    and blends where bands overlap.
  - **Colour** (NXS2, XDJ): the player's colour per entry.
  - **Blue** (CDJ-2000nexus): blue, whiter where the player marks it,
    shaded lighter toward the centre line.
- **Overviews:** stacked from the bottom as a CDJ-3000 stacks them, scaled
  to the track's loudest part, the played part dimmed.
- **The loop** is shaded behind the waveform, with its ends marked.

`OPENDECK_LINK_DEMO=1` shows two demo decks for layout work away from a
network. They play `amplificate.mp3` (or `OPENDECK_LINK_DEMO=<file>`),
analysed into what a player would send: deck 1 the 3-band waveform of a
CDJ-3000, deck 2 the blue waveform of a CDJ-2000nexus, looping 8 beats.

## Without the CDJ player (the default)

The app's built-in CDJ player is switched off; `crate::cdj_enabled()`
decides. All of its code, and all of the Pro DJ Link code, stays in the
codebase. In this mode the app:

- **Shows:** X-PAD and SAMPLER only. There is no DECK tab, no DECK clock
  source, and no CAPTURE.
- **Plays no track.** None is loaded at launch; on iOS the demo track is
  neither seeded into Documents nor bundled (`FREEDJ_NO_TRACK=1` in
  `ios-unsigned.yml`).
- **On Pro DJ Link, announces and listens only:**
  - It claims a player number, so the other players send it their status.
  - It hears the master's beats and status, so GROOVE follows the master.
  - It sends no beats, status or position packets, never takes master,
    serves no media (dbserver / NFS), sends no media-slot queries
    (`LinkState::browse_media`), and runs no stemd server. The LINK page's
    TRACK DATA reads (above) are the only requests it makes of the players.
- **Ignores control surfaces and deck keys.** They drive the player only.

Why: an XDJ-XZ hung, beyond its power button, while the app's player was
on the network in full-send mode. The desktop build already defaulted to
receive-only for a similar XDJ freeze.

`OPENDECK_CDJ=1` brings the player back (desktop development), as a third
page, **DECK**. It keeps playing whatever page is up. With it, F1 shows
the deck and `OPENDECK_GROOVE=0` hides the tab bar. The bar is always off
on the bare CDJ-3000 LCD. Tests always run with the player.

## X-PAD

The pads work like the ones on a DJ effects unit:

- **Pads**: KICK, SNARE, CLAP and HI-HAT. A tap plays the sound now. HIT
  QUANTIZE (1/4, 1/8 or 1/16 beat) moves a tap to the nearest grid line.
- **ROLL strip**: 1, 1/2, 1/4 and 1/8 beat. Hold a pad and touch a
  division to roll that pad on the beat. Slide along the strip to change
  the rate. Touching the strip with no pad held rolls the selected pad
  (the last one hit).
- **ROLL HOLD**: while it is on, the roll keeps going after the fingers
  lift, and its division stays lit on the strip.
  - Tap another pad to move the held roll there, at the same division.
  - Touch another division to change its rate.
  - Tap the held pad, or press HOLD again, to stop it.
  - Several pads held on the strip at once stay held together.
  - A held roll keeps going while another page is up.
- **PITCH strip**, left of the pads: drag up or down to bend by up to ±12
  semitones. The bend also reaches sounds that are already ringing. It
  stays where it is left; PITCH RESET (under it) brings it back to 0.

**The sounds** are RMX-1000-style one-shots bundled with the app
(`crates/app/assets/xpad/`, loaded by `drums.rs`).
- **The files:** each is one hit, trimmed to its sound plus 10 ms, and
  kept as recorded (mono, 16-bit, 44.1 kHz).
- **At start-up:**
  - they are resampled to the interface's rate, so they play at their
    own pitch at 44.1 or 48 kHz;
  - they are raised together until the loudest peaks at 0.82, keeping
    their balance as recorded.
- **If a file can't be read,** that pad uses a synthesised sound instead.

**Tempo and pitch are separate.** A hit has no tempo. The BPM only decides
when hits land (rolls and HIT QUANTIZE), and a hit cuts off the same pad's
last one. Only the PITCH strip changes how a hit sounds.

## SAMPLER

The page works like a DAW's session view driven from a pad controller: an
8 × 8 grid of clip slots, and under it the panels the DAW keeps beside its
grid.

### The grid

- **Tracks.** Each column is a track that plays one clip at a time. Each
  track has a stop key, MUTE (on the track number) and a fader (MIX
  panel).
- **Launching.** Tap a filled slot to launch it and select it. Launches and
  stops land on the next LAUNCH QUANTIZE boundary: NONE, 1 BEAT, 1 BAR (the
  default), 2 BARS or 4 BARS. A press up to about 1/8 beat late still lands
  on the bar.
- **Scenes.** The ▶ keys launch a whole row. Clips already playing carry
  on, and tracks with nothing in the row stop.
- **Empty slots.** Tapping one selects it and opens BROWSE.
- **SLOTS: SELECT.** Taps only select (and open CLIP), so you can edit
  without launching.

### BROWSE

- **Places** down the side:
  - LOOPS: on the iPad, Files → On My iPad → OpenDeck DJ → Loops. On the
    desktop, `$HOME/Music/Loops` or `OPENDECK_LOOPS`.
  - DOCUMENTS (iPad), or MUSIC / HOME (desktop).
  - DECK FOLDER: where the loaded track is.
  - Every USB drive the app can read.
  - On the iPad, ADD DRIVE… grants one with the system picker.
- **Files.** Folders and audio files are listed beside the places. Tap a
  file to preview it (PREVIEW ON).
- **Loading.** Tap a file again, or press LOAD INTO t·s, to put it in the
  selected slot. Or hold it still for a moment and drag it onto any slot.
- **Capture.** CAPTURE DECK LOOP copies the deck's active loop into the
  selected slot. It is written to Loops as a WAV, so it is there next
  launch.
- **Preview routing.** The preview plays on outputs 3/4 when the interface
  has them, so you can cue it on the mixer. Otherwise it plays with GROOVE
  on 1/2. It has its own level.

### How a file is read (auto-warp)

- **BPM in the name** (`drums 124bpm.wav`): a loop at exactly that tempo.
- **Shorter than 1.6 s:** a one-shot. WARP is OFF, it plays once, and
  LAUNCH is TRIGGER.
- **Longer than 8 s:** beat-analysed (tempo and first beat). The region
  starts on that beat and runs for whole bars.
- **Anything else:** a loop of the power-of-two number of beats nearest
  the current tempo.

### CLIP

The selected slot's sample:

- **Waveform.** It shows the beat grid and the playhead. Drag S or E to set
  the region, or drag inside it to move it. Warped clips snap to 1/16.
- **WARP:**
  - **KEY-LOCK**: locked to the tempo at its own pitch.
  - **RE-PITCH**: locked to the tempo, with pitch following tempo.
  - **OFF**: plays at its own speed whatever the tempo.
- **LOOP:** on, or play once.
- **LAUNCH:**
  - **TRIGGER**: every press restarts it.
  - **GATE**: plays while the pad is held.
  - **TOGGLE**: a press starts it, the next press stops it.
- **BPM ÷ 2 / × 2** fixes a tempo read an octave off.
- **TRANSPOSE:** ±24 semitones (KEY-LOCK and OFF).
- **GAIN:** −30 to +12 dB.
- **CLEAR** empties the slot.

Edits to a playing clip crossfade in without stopping it. Slots, settings
and levels are saved in `groove.json` in the app data folder.

### KEY-LOCK

A key-locked clip is time-stretched to the current tempo on a worker
thread (`warp.rs`). Bungee is the default (about 0.1 s per bar);
`OPENDECK_WARP=rubberband` uses Rubber Band R3 instead, at about ten
times the cost. The engine plays the result as an ordinary clip locked to
the beat. When the tempo settles somewhere new (0.4 s without change)
playing clips are rendered first. Until a render is in, a clip plays
re-pitched. At its own tempo with no transpose, the file plays as it is.

A loop is rendered from the stretcher's second pass over it, so both ends
are in steady state and it wraps without a seam.

## The clock

The engine (`engine.rs`) runs its own beat counter in the audio callback,
so launches and roll hits are sample-exact. A synced clip's read position
is a function of that counter, so it cannot drift. Every UI frame,
`clock.rs` corrects a fraction of the bar phase error against a reference.
It jumps only when the reference changes, or when the error stays large.
The reference, in AUTO:

1. **LINK**: the Pro DJ Link tempo master's beat packets (tempo and beat
   within the bar), when another player is master and playing.
2. **DECK** (only with the CDJ player): this deck's audible beat, while it
   plays straight through. During a deck loop, a held cue or a jog nudge,
   the clock free-runs.
3. **LINK**: a player that is playing when there is no master.
4. **INTERNAL**: the last tempo, or one set with − / TAP / +.

The source key cycles AUTO, LINK, DECK and INT. Against LINK, OFFSET
(± ms) trims for the audio interface's latency by ear.

## Audio routing

GROOVE is mixed in the deck's own output callback (`audio.rs`,
`OutputFill::fill`). It uses no extra stream or thread, and it plays
whether or not the deck does.

- **Default.** GROOVE plays on outputs 1/2 with the deck.
- **OUTPUT 3-4.** GROOVE moves to outputs 3/4, its own mixer channel, when
  the device has four outputs.
- **iPad.** `ios/freedj/main.m` asks AVAudioSession for four outputs when
  the interface has them. The interface must be connected before launch.
- **The deck stays on 1/2.** The deck's processor copies its right channel
  into every channel past 2. GROOVE silences those channels, so outputs
  3/4 carry GROOVE, the preview, or nothing.

## Real-time rules

The callback does no allocation, locking (`try_lock` on an uncontended
mutex), I/O or logging. Commands arrive on an rtrb ring. Clips are `Arc`s
whose last reference is always dropped on the UI thread: the engine hands
every clip it lets go of back on a `trash` ring.

## Open

- **Text search in BROWSE.** iOS's on-screen keyboard is not wired to egui
  here.
- **Loading your own samples onto the four X-PAD pads.**
- **Slicing.** Chopping one sample across pads, as a drum sampler does.
- **MIDI.** Mapping the grid and pads to a hardware pad controller
  (`controllers.toml`).
- **Hot-plug.** Rebuilding the stream when an interface is plugged in
  after launch.

## Dev switches

- `OPENDECK_TAB=xpad|sampler` opens on that page.
- `OPENDECK_GROOVE_SCENE=n` launches scene *n* at start.
- `OPENDECK_GROOVE_PANEL=browse|clip` opens that panel.
- `OPENDECK_GROOVE_BPM` sets the INTERNAL tempo for one run.
