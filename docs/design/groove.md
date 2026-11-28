# GROOVE: X-PAD drum pads and a clip sampler beside the deck

Status: **implemented** (`crates/app/src/groove/`). Tested on the desktop
(Windows) and in unit tests. Not yet run on an iPad.

A tab bar over the deck switches between three pages: **DECK** (the deck
as before), **X-PAD** and **SAMPLER**. The deck keeps playing whatever
page is up. On a desktop, F1 / F2 / F3 switch pages and 1–4 play the pads.
`OPENDECK_GROOVE=0` hides the bar. It is always off on the bare CDJ-3000
LCD.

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
- **PITCH strip**: drag up or down to bend by up to ±12 semitones. The
  bend also reaches sounds that are already ringing. It stays where it is
  left; PITCH RESET brings it back to 0.

The sounds are synthesised at start-up (`drums.rs`). Nothing is sampled or
bundled.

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
2. **DECK**: this deck's audible beat, while it plays straight through.
   During a deck loop, a held cue or a jog nudge, the clock free-runs.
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
