//! A call between a device and its box, over one WebSocket at `/v1/voice`.
//!
//! The upgrade request is signed like any other. After it, the device
//! sends what its microphone hears as binary frames: 16-bit little-endian
//! mono PCM at `CALL_RATE_IN`. The box sends the voice back as binary
//! frames: four bytes naming the generation (little-endian), then 16-bit
//! little-endian mono PCM at `CALL_RATE_OUT`. Everything else is JSON in
//! text frames: `CallSays` from the device, `CallHears` from the box.

use serde::{Deserialize, Serialize};

pub const CALL_RATE_IN: u32 = 16_000;
pub const CALL_RATE_OUT: u32 = 24_000;

/// What the device tells the box during a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CallSays {
    /// The microphone was switched off or on. While off, the box takes no audio.
    Mute { on: bool },
    /// The person cut the voice off: the device has stopped playing already.
    Interrupt,
    /// The person hung up.
    End,
}

/// What the box tells the device during a call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CallHears {
    /// The call is on: who hears and speaks, and which model answers.
    Ready { provider: String, model: String },
    /// What the box is doing now.
    State {
        state: CallState,
        /// For `speaking`: how long after the person stopped the voice began, in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_ms: Option<u64>,
    },
    /// Words as they were heard or are spoken. `who` is `you` or `sprite`;
    /// what the person says comes whole each time, and `last` when it is complete.
    Caption { who: String, text: String, last: bool },
    /// Stop playing, and drop the audio of every generation before this one.
    /// The voice is at its full loudness again after it.
    Cut { generation: u32 },
    /// The person may be starting to talk: the voice goes on more softly
    /// while `on`, and at its full loudness again when it is not.
    Lower { on: bool },
    /// Something on Sprite's mind while it works on the answer, for the
    /// cloud to lean toward. It belongs to what the person said last; more
    /// than one may come, each shown in turn.
    Shape(CallShape),
    /// The call cannot go on, and why, in words for the person.
    Failed { why: String },
    /// The call is over.
    Ended,
}

/// A rough shape, drawn by the model in a few brush strokes. Across goes
/// from -1 (left) to 1 (right), up from -1 (bottom) to 1 (top); the device
/// fits it to the room it has.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallShape {
    /// What it resembles, in a few words.
    pub like: String,
    /// How strongly Sprite is drawn to it, from 0 to 1: how near the cloud comes.
    pub affinity: f32,
    pub parts: Vec<CallStroke>,
}

/// One brush stroke: a smooth curve through its points, or a round lump at one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallStroke {
    pub path: Vec<[f32; 2]>,
    /// The radius of the brush.
    pub wide: f32,
    #[serde(default)]
    pub closed: bool,
    /// A closed one is filled in.
    #[serde(default)]
    pub fill: bool,
    /// How it moves: grains stream along it (-1 to 1), it rocks (0 to 1),
    /// swells and shrinks (0 to 1), goes round (-1 to 1).
    #[serde(default)]
    pub flow: f32,
    #[serde(default)]
    pub sway: f32,
    #[serde(default)]
    pub pulse: f32,
    #[serde(default)]
    pub turn: f32,
    /// The point it rocks or goes round about; its own middle when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<[f32; 2]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallState {
    Listening,
    /// The person finished saying something and the answer is being worked on.
    Thinking,
    Speaking,
}

/// Which voice service a person's calls go through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceInfo {
    /// "mistral" or "openai".
    pub provider: String,
    /// Whether the box has a key for OpenAI's voice.
    pub openai: bool,
}

/// A change to it; what is left out stays as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceSet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The key for OpenAI's voice; empty takes it away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_key: Option<String>,
}
