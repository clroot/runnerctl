use crate::config::{AppAuth, Pool};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldUpdate<T> {
    #[default]
    Keep,
    Set(T),
    Clear,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Request {
    Status {
        pool: Option<String>,
    },
    Add {
        pool: Pool,
    },
    Start {
        pool: Option<String>,
        all: bool,
    },
    Stop {
        pool: Option<String>,
        all: bool,
        force: bool,
    },
    Restart {
        pool: Option<String>,
        all: bool,
        force: bool,
    },
    Scale {
        pool: String,
        replicas: u32,
    },
    Update {
        pool: String,
        #[serde(default)]
        cpus: FieldUpdate<f64>,
        #[serde(default)]
        memory: FieldUpdate<String>,
    },
    Remove {
        pool: String,
        force: bool,
    },
    Upgrade {
        pool: String,
        image: String,
    },
    Apply {
        text: String,
        revision: u64,
    },
    Auth {
        profile: String,
        #[serde(default)]
        credential: String,
        #[serde(default)]
        app: Option<AppAuth>,
    },
    Logs {
        pool: String,
        id: String,
    },
    Doctor,
}
impl Request {
    pub fn changes_config(&self) -> bool {
        matches!(
            self,
            Self::Add { .. }
                | Self::Scale { .. }
                | Self::Update { .. }
                | Self::Upgrade { .. }
                | Self::Auth { .. }
        )
    }
}
#[derive(Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    pub data: Value,
}
