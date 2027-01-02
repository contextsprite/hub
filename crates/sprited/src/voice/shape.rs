//! What is on Sprite's mind while it works on an answer in a call, as a
//! rough shape for the cloud on the screen to lean toward. The model draws
//! it: a few brush strokes, and how strongly it feels drawn to it. It is
//! told how a shape is written down, never which shapes there are.
//!
//! It is asked beside the answer and never waited for: an answer that is
//! there first is spoken, and the shape is dropped. One is asked at a time,
//! so that the first is there soon; another only while the work goes on.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sprite_proto::{CallShape, CallStroke};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::hub::Hub;
use crate::store::Store;

const ASK: &str = "You are Sprite, a personal assistant on a voice call. On screen you are a cloud of glowing grains. \
While you think or use tools, the cloud can lean toward a rough shape of whatever is on your mind, \
the way a real cloud half resembles something. You choose what, freely: a thing, a creature, a place, a gesture, a feeling. \
Choose one simple thing with a plain, familiar outline, that a small child could draw in two or three strokes and anyone would know at a glance. \
If what comes to mind is complicated, take its simplest telling piece, or something simpler that stands for it. Never a scene, and never two things together.

Be quick: take the first thing that comes to mind and draw it at once, without planning, weighing or checking it. Rough is right. \
You are given what the person just said. Do not answer it: another part of you does. Answer with one JSON object:
{\"steps\":[STEP]}
with one step, for the first thing you would look into or do; when you have drawn some already, for the next thing, and of something else.
STEP = {\"like\":\"what the shape resembles, 1 to 4 words\",
 \"affinity\":0 to 1, how strongly you feel drawn to it (a vague mood is low, a clear picture is high),
 \"parts\":[PART, ...]}
PART = {\"path\":[[x,y],...], \"wide\":thickness, \"closed\":true or false, \"fill\":true to fill a closed path in, and optionally how it moves:
 \"flow\": -1 to 1, grains stream along the path; \"sway\": 0 to 1, it rocks; \"pulse\": 0 to 1, it swells and shrinks;
 \"turn\": -1 to 1, it goes round; \"about\":[x,y], the point it rocks or turns about}
x goes from -1 (left) to 1 (right), y from -1 (bottom) to 1 (top). A path is a brush stroke through 1 to 10 points, drawn as a smooth curve; \
one point is a round lump. \"wide\" is the radius of the brush: .03 is a thin line, .1 a limb, .3 a big lump. \
Use 1 to 3 parts, fewer when you can, and no more points than the outline needs. A filled body reads better than an outline. \
Get the big proportions right, use the whole space, leave out all detail inside it, and leave gaps between parts that should read apart. \
Move only what would move in life. Write numbers with at most two decimals. No text outside the JSON.";

/// The most shapes asked for one thing the person said, strokes in a
/// shape, and points in a stroke.
const MOST_SHAPES: usize = 3;
const MOST_PARTS: usize = 8;
const MOST_POINTS: usize = 24;
/// The most of what was said that is sent, in characters.
const MOST_SAID: usize = 400;

/// The shapes for what the person said last. Starting again, or stopping,
/// drops the ones before, and the request for them if it is still going.
#[derive(Default)]
pub struct Shapes(Option<UnboundedReceiver<CallShape>>);

impl Shapes {
    pub fn start(&mut self, hub: &Arc<Hub>, store: &Arc<Store>, said: &str) {
        let (to, from) = unbounded_channel();
        self.0 = Some(from);
        tokio::spawn(draw(hub.clone(), store.clone(), said.chars().take(MOST_SAID).collect(), to));
    }

    pub fn stop(&mut self) {
        self.0 = None;
    }

    /// The next shape; never comes back when there is none to wait for.
    pub async fn next(&mut self) -> CallShape {
        if let Some(from) = self.0.as_mut() {
            if let Some(shape) = from.recv().await {
                return shape;
            }
            self.0 = None;
        }
        std::future::pending().await
    }
}

/// The model asked: a quick one that can draw, if this box can ask it.
/// Smaller ones answer sooner, and draw nothing anyone would know.
fn model(store: &Store) -> String {
    ["mistral-5-flash", "claude-haiku-5-5"]
        .into_iter()
        .find(|m| crate::model::usable(store, m))
        .map_or_else(|| crate::model::name(store), str::to_string)
}

async fn draw(hub: Arc<Hub>, store: Arc<Store>, said: String, to: UnboundedSender<CallShape>) {
    let model = model(&store);
    let mut drawn: Vec<String> = Vec::new();
    while drawn.len() < MOST_SHAPES {
        let about = if drawn.is_empty() {
            said.clone()
        } else {
            format!(
                "{said}\n\n[You have drawn these already: {}. Draw something quite different now.]",
                drawn.join(", ")
            )
        };
        let mut body = json!({ "max_tokens": 3000, "system": ASK, "messages": [{ "role": "user", "content": about }] });
        // Thinking long would bring the shape after the answer. Only these take the word for it.
        if model.starts_with("mistral-5") {
            body["reasoning_effort"] = json!("low");
        }
        let _ = store.log_access(
            "model",
            &model,
            "shape",
            &said.chars().take(120).collect::<String>(),
            true,
            &format!("{ASK}\n\n{about}"),
        );
        let asked = crate::model::Asked {
            task: "shape",
            step: "",
            run: "",
        };
        let found = Mutex::new((Reader::default(), None));
        let heard = |words: &str| {
            let mut found = found.lock().unwrap_or_else(|e| e.into_inner());
            for shape in found.0.feed(words) {
                found.1 = Some(shape.like.clone());
                let _ = to.send(shape);
            }
        };
        tokio::select! {
            _ = to.closed() => return,
            // No shape is no trouble: the cloud goes round as it does without one.
            _ = hub.model_turn_heard(&store, &asked, body, Some(&heard), Some(&model)) => {}
        }
        match found.into_inner().unwrap_or_else(|e| e.into_inner()).1 {
            Some(like) => drawn.push(like),
            None => return,
        }
    }
}

/// Finds the step in the model's answer as soon as it is written in full.
#[derive(Default)]
struct Reader {
    text: String,
    /// Where the next step starts, once the list has.
    at: Option<usize>,
    done: bool,
}

impl Reader {
    fn feed(&mut self, words: &str) -> Vec<CallShape> {
        let mut out = Vec::new();
        if self.done {
            return out;
        }
        self.text.push_str(words);
        if self.at.is_none() {
            self.at = self
                .text
                .find("\"steps\"")
                .and_then(|steps| self.text[steps..].find('[').map(|list| steps + list + 1));
        }
        while let Some(at) = self.at {
            let rest = &self.text[at..];
            let start = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
            if !start.starts_with('{') {
                self.done = !start.is_empty();
                break;
            }
            let mut steps = serde_json::Deserializer::from_str(start).into_iter::<Value>();
            match steps.next() {
                Some(Ok(step)) => {
                    self.at = Some(at + rest.len() - start.len() + steps.byte_offset());
                    if let Some(shape) = shape(&step) {
                        out.push(shape);
                        // One is what was asked for.
                        self.done = true;
                        break;
                    }
                }
                Some(Err(e)) if !e.is_eof() => {
                    self.done = true;
                    break;
                }
                _ => break,
            }
        }
        out
    }
}

/// A step as the device is told it: every number within its bounds, and
/// what cannot be read left out. None when nothing is left to draw.
fn shape(step: &Value) -> Option<CallShape> {
    let number = |v: &Value, low: f64, high: f64, or: f64| v.as_f64().unwrap_or(or).clamp(low, high) as f32;
    let point = |v: &Value| -> Option<[f32; 2]> {
        let (x, y) = (v.get(0)?.as_f64()?, v.get(1)?.as_f64()?);
        Some([x.clamp(-2.0, 2.0) as f32, y.clamp(-2.0, 2.0) as f32])
    };
    let parts: Vec<CallStroke> = step["parts"]
        .as_array()?
        .iter()
        .take(MOST_PARTS)
        .filter_map(|part| {
            let path: Vec<[f32; 2]> = part["path"].as_array()?.iter().filter_map(point).take(MOST_POINTS).collect();
            (!path.is_empty()).then(|| CallStroke {
                path,
                wide: number(&part["wide"], 0.02, 0.6, 0.08),
                closed: part["closed"] == true,
                fill: part["fill"] == true,
                flow: number(&part["flow"], -1.0, 1.0, 0.0),
                sway: number(&part["sway"], 0.0, 1.0, 0.0),
                pulse: number(&part["pulse"], 0.0, 1.0, 0.0),
                turn: number(&part["turn"], -1.0, 1.0, 0.0),
                about: point(&part["about"]),
            })
        })
        .collect();
    (!parts.is_empty()).then(|| CallShape {
        like: step["like"].as_str().unwrap_or("").chars().take(60).collect(),
        affinity: number(&step["affinity"], 0.0, 1.0, 0.6),
        parts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shape_is_found_as_soon_as_it_is_written() {
        let answer = "```json\n{\"steps\": [{\"like\":\"nothing\",\"parts\":[]}, \
            {\"like\":\"a [kite]\",\"affinity\":7,\"parts\":[{\"path\":[[0,9],[\"x\",1],[0.5,0]],\"closed\":true,\"sway\":0.5,\"about\":[0,-1]}]}, \
            {\"like\":\"sun\",\"parts\":[{\"path\":[[0,0]]}]}]}\n```";
        let mut reader = Reader::default();
        let mut found = Vec::new();
        for (i, letter) in answer.char_indices() {
            found.extend(reader.feed(&letter.to_string()).into_iter().map(|shape| (i, shape)));
        }
        // The first that can be drawn, before the rest was written; its numbers kept within bounds.
        assert_eq!(found.len(), 1);
        let (at, kite) = &found[0];
        assert!(*at < answer.find("sun").unwrap());
        assert_eq!((kite.like.as_str(), kite.affinity, kite.parts[0].wide), ("a [kite]", 1.0, 0.08));
        assert_eq!(kite.parts[0].path, [[0.0, 2.0], [0.5, 0.0]]);
        assert_eq!((kite.parts[0].about, kite.parts[0].sway), (Some([0.0, -1.0]), 0.5));
    }

    #[test]
    fn an_answer_that_is_no_shape_gives_none() {
        for answer in [
            "Sorry, no.",
            "{\"steps\":[\"cat\"]}",
            "{\"steps\":[{\"like\" \"cat\"}]}",
            "{\"steps\":[]}",
            "{\"steps\":[{\"parts\":3}]}",
        ] {
            assert_eq!(Reader::default().feed(answer), [], "{answer}");
        }
    }
}
