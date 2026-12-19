//! Commands for a particular browser executor, never arbitrary JavaScript.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserOp {
    Open {
        url: String,
    },
    Read,
    Tap {
        document: String,
        reference: u32,
    },
    Type {
        document: String,
        reference: u32,
        text: String,
    },
    Select {
        document: String,
        reference: u32,
        value: String,
    },
    Scroll {
        direction: String,
        amount: Option<u32>,
    },
    Back,
    Wait {
        seconds: u32,
    },
    /// Something only the person can do in the page, such as signing in:
    /// the phone shows them the words and waits until they say it is done.
    Ask {
        text: String,
    },
    /// Ask the person whether Sprite may use a website it has not used
    /// before. On their yes the phone adds it to the allowed websites.
    Permit {
        host: String,
    },
    Close,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserStep {
    pub id: String,
    pub session: String,
    pub executor: String,
    /// Empty selects the only listening device; ambiguity is refused.
    pub device: String,
    pub model: String,
    pub why: String,
    pub confirm: bool,
    pub action: BrowserOp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrowserDelivery {
    pub step: BrowserStep,
    pub delivery: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserExecution {
    NotExecuted,
    Executed,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserSeen {
    pub id: String,
    pub session: String,
    pub delivery: String,
    pub ok: bool,
    pub execution: BrowserExecution,
    pub code: String,
    pub error: String,
    pub url: String,
    pub title: String,
    pub document: String,
    pub outline: String,
    pub truncated: bool,
    pub dialogs: Vec<String>,
    /// Reserved; the first executor deliberately does not capture pictures.
    pub shot: Option<String>,
    /// The ids of the files this step downloaded, handed to the box by the
    /// same phone before it answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}

impl BrowserSeen {
    pub fn failed(d: &BrowserDelivery, code: &str, error: &str, execution: BrowserExecution) -> Self {
        Self {
            id: d.step.id.clone(),
            session: d.step.session.clone(),
            delivery: d.delivery.clone(),
            ok: false,
            execution,
            code: code.into(),
            error: error.into(),
            url: String::new(),
            title: String::new(),
            document: String::new(),
            outline: String::new(),
            truncated: false,
            dialogs: vec![],
            shot: None,
            files: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserRecord {
    pub id: String,
    pub session: String,
    pub at: u64,
    pub op: String,
    pub why: String,
    pub state: String,
    pub result: Option<BrowserSeen>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserControl {
    pub session: String,
    pub executor: String,
    pub state: String,
}
