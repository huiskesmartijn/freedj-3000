//! GROOVE: two performance pages beside the deck.
//!
//! - **X-PAD** — four drum pads (kick, snare, clap, hi-hat) played on top of
//!   whatever the deck plays, rolled on the beat from a ROLL strip
//!   (1, 1/2, 1/4, 1/8 beat; HOLD keeps a roll going) and bent ±12
//!   semitones from a PITCH strip, the way a DJ effects unit's pads work.
//! - **SAMPLER** — an 8 × 8 clip launcher in the manner of a DAW's session
//!   view on a pad controller: each column a track that plays one clip at a
//!   time, rows launched as scenes, launches and stops quantised to the bar;
//!   a browser to preview samples and drop them on slots, and a clip view
//!   to set each one's region, warp (key-locked, re-pitched or unwarped),
//!   loop or one-shot, launch mode, transpose and gain.
//!
//! Both follow one beat clock that locks onto the Pro DJ Link tempo master
//! (or this deck), so loops and rolls sit on the same downbeats as the other
//! players.  The audio is mixed in the deck's own output callback, on outputs
//! 1/2 with the deck or on 3/4 (its own mixer channel) when the interface
//! has them.
//!
//! - `engine`  — the real-time side (voices, clips, the clock counter)
//! - `clock`   — keeping that clock on the network's / the deck's beat
//! - `drums`   — the synthesised pad sounds
//! - `clips`   — reading files (auto-warp), CAPTURE, demos, the saved session
//! - `slot`    — a loaded slot: its sample, settings and KEY-LOCK render
//! - `warp`    — KEY-LOCK time-stretching on a worker thread
//! - `browser` — places and folders for the BROWSE panel
//! - `ui`      — the tab bar, X-PAD, and what the pages share
//! - `sampler` — the SAMPLER page and its MIX / BROWSE / CLIP panels

pub mod browser;
pub mod clips;
pub mod clock;
pub mod drums;
pub mod engine;
pub mod linkview;
pub mod sampler;
pub mod slot;
pub mod ui;
pub mod warp;
pub mod wave;

pub use ui::{DeckInfo, Groove, Tab, TAB_H};
