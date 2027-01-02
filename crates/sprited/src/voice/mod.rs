//! Talking with the box out loud. A call belongs to one conversation:
//! what the person says in it is written down and asked as in chat, and
//! the answer is spoken while it is being written. The conversation, the
//! tools and what waits for a yes are the same as when they type.

pub mod call;
pub mod mistral;
pub mod openai;
pub mod phrases;
pub mod shape;

use crate::hub::Hub;
use crate::store::Store;

/// What a call is told of an answer in its conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spoken {
    /// More words of it, as the model writes them.
    Words(String),
    /// It is complete, or was stopped.
    End,
    /// It failed, and why, in words for the person.
    Failed(String),
    /// The person started another call: this one is over.
    Over,
}

/// Where a call listens for the answers in its conversation.
pub type Ear = tokio::sync::mpsc::UnboundedSender<Spoken>;

const MODEL: &str = "voice_model";

/// The model that answers in a call: the one the person chose for it,
/// else Mistral's quick one, whatever model they chat with. A call needs
/// Mistral's key for the voice, so that one can always be asked.
pub fn model(store: &Store) -> String {
    let chosen = store.meta(MODEL).ok().flatten().unwrap_or_default();
    [chosen.as_str(), "mistral-5-flash"]
        .into_iter()
        .find(|m| crate::model::usable(store, m))
        .map_or_else(|| crate::model::name(store), str::to_string)
}

/// What the model is told when its answer is spoken.
pub const SPOKEN: &str = "\n\nThey are talking with you in a call: what they said reached you as words written down from their voice, \
     and your answer is spoken aloud while you write it. So write for the ear. \
     Short, plain sentences, the answer first, and as a rule no more than three; they can ask for more. \
     No Markdown, no lists, no links, no emoji, nothing that only reads well on a screen. \
     Say figures the way people say them: times as \"half past three\" or \"three thirty\", amounts rounded unless the exact figure matters, dates as \"Friday the third\". \
     The line you write before using tools is spoken too, before you know how it turns out: make it a few words to fill the wait, \
     such as \"Let me look at Friday.\" or \"One moment.\", with nothing of the answer in it. \
     When the tools are done, say what came of it once: do not say again what you said while they waited. \
     When you show a card or a view, or something waits for their yes, say in one sentence what is on their screen now; do not read it out. \
     When a name or a number may have been misheard, say it back and ask.";

/// What a call is told when the person starts another.
pub const OVER: &str = "You started another call, so this one ended.";

impl Hub {
    /// A call starts listening to a conversation. A person is in one call
    /// at a time, whatever the device or conversation: a new one ends the
    /// one before.
    pub fn ear_set(&self, person_id: &str, thread: &str, ear: Ear) {
        let before = self.ears.lock().unwrap().insert(person_id.to_string(), (thread.to_string(), ear));
        if let Some((_, before)) = before {
            let _ = before.send(Spoken::Over);
        }
    }

    /// The call is over, unless another took its place meanwhile.
    pub fn ear_clear(&self, person_id: &str, ear: &Ear) {
        let mut ears = self.ears.lock().unwrap();
        if ears.get(person_id).is_some_and(|(_, e)| e.same_channel(ear)) {
            ears.remove(person_id);
        }
    }

    /// The call listening to this conversation, if one is.
    pub(crate) fn ear(&self, person_id: &str, thread: &str) -> Option<Ear> {
        let mut ears = self.ears.lock().unwrap();
        if ears.get(person_id).is_some_and(|(_, e)| e.is_closed()) {
            ears.remove(person_id);
        }
        ears.get(person_id).filter(|(at, _)| at == thread).map(|(_, e)| e.clone())
    }
}
