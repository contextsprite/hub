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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// The call cannot go on, and why, in words for the person.
    Failed { why: String },
    /// The call is over.
    Ended,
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
