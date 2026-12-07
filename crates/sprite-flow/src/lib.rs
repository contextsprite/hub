//! Workflows as data.
//!
//! A workflow is a statechart kept as JSON: named events, how a run starts,
//! and states. Everything that needs an input is a state. A state waits for
//! its input to arrive (an item from a source, the person's reply, time) or
//! polls for it (a tool of a plugin, every so often), and its exits are
//! checks on that input. Permission is an input too: an approval gate is a
//! state with the exits yes, no and no answer. Things are only done on
//! entering a state or on the way out of one.
//!
//! This crate holds what does not need a box to run: the definition and
//! its validation ([`def`]), the condition language ([`cond`]), a workflow
//! put in words ([`words`]), and the diagram, as positions for an app to
//! draw and as a picture for an assistant to show ([`graph`], [`svg`]).

pub mod cond;
pub mod def;
pub mod graph;
pub mod svg;
pub mod time;
pub mod words;

pub use cond::Cond;
pub use def::*;
pub use graph::{Graph, graph};
