use std::rc::Rc;

use serde::{Deserialize, Serialize};

/// Where a lookup's answer came from: Workers Cache, R2 behind it, or nowhere (so it's made).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Hit,
    R2,
    Miss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepName {
    Resolve,
    Deps,
    Compile,
    Link,
    Run,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheWhat {
    Resolve,
    Deps,
    Unit,
    Build,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerName {
    #[serde(rename = "compiler")]
    Compiler,
    #[serde(rename = "dynamic")]
    Dynamic,
    #[serde(rename = "crates.io")]
    CratesIo,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum RunEvent {
    Step {
        step: StepName,
        state: State,
        #[serde(skip_serializing_if = "Option::is_none")]
        ok: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cached: Option<bool>,
    },
    Cache {
        what: CacheWhat,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        outcome: Outcome,
        ms: f64,
    },
    Unit {
        id: String,
        state: State,
        #[serde(skip_serializing_if = "Option::is_none")]
        ok: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cached: Option<bool>,
        #[serde(rename = "procMacro", skip_serializing_if = "Option::is_none")]
        proc_macro: Option<bool>,
        #[serde(rename = "buildScript", skip_serializing_if = "Option::is_none")]
        build_script: Option<bool>,
    },
    Work {
        id: String,
        worker: WorkerName,
        what: String,
        state: State,
        #[serde(skip_serializing_if = "Option::is_none")]
        ok: Option<bool>,
    },
}

pub type Emit = Rc<dyn Fn(RunEvent)>;

pub fn ignore_emit() -> Emit {
    Rc::new(|_| {})
}
