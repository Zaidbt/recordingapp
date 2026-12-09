//! Vox Studio audio engine.
//!
//! Internal format: 48 kHz, mono, 32-bit float. Sources are memory-mapped,
//! edits are non-destructive (a list of clips), processing runs in real time
//! for playback and offline for export.

pub mod analysis;
pub mod breath;
pub mod chain;
pub mod declick;
pub mod dfn;
pub mod denoise;
pub mod dsp;
pub mod fx;
pub mod io;
pub mod music;
pub mod noiseprint;
pub mod project;
pub mod source;
pub mod timeline;

pub use chain::{Analysis, Chain, Params};
pub use project::{ExportOptions, Project, SR};
pub use timeline::{Clip, Timeline};
