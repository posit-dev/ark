/*
 * suspend.rs
 *
 * Copyright (C) 2026 Posit Software, PBC. All rights reserved.
 *
 */

//! Messages of the kernel suspend protocol: `suspend_request` and
//! `restore_request` on the control channel, and their progress and
//! completion messages on IOPub.

use serde::Deserialize;
use serde::Serialize;

use crate::wire::jupyter_message::MessageType;
use crate::wire::jupyter_message::Status;

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SuspendAction {
    Check,
    Start,
    Cancel,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Unserializable {
    #[default]
    Skip,
    Block,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SuspendRequest {
    pub version: u32,
    pub action: SuspendAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub unserializable: Unserializable,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct SuspendBlocker {
    pub kind: String,
    pub message: String,
    #[serde(default)]
    pub objects: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct SkippedObject {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SuspendReply {
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub blockers: Vec<SuspendBlocker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_count: Option<u64>,
}

impl SuspendReply {
    pub fn ok() -> Self {
        Self {
            status: Status::Ok,
            error: None,
            blockers: vec![],
            estimate_bytes: None,
            object_count: None,
        }
    }

    pub fn error(error: &str) -> Self {
        Self {
            status: Status::Error,
            error: Some(String::from(error)),
            ..Self::ok()
        }
    }

    pub fn blocked(blockers: Vec<SuspendBlocker>) -> Self {
        Self {
            blockers,
            ..Self::error("blocked")
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SuspendProgress {
    pub objects_done: u64,
    pub objects_total: u64,
    pub bytes_done: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SuspendCompleteStatus {
    Ok,
    Error,
    Cancelled,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SuspendComplete {
    pub status: SuspendCompleteStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub bytes: u64,
    pub object_count: u64,
    #[serde(default)]
    pub skipped: Vec<SkippedObject>,
    #[serde(default)]
    pub blockers: Vec<SuspendBlocker>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum RestoreAction {
    Prepare,
    Load,
    Pause,
    Discard,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RestoreRequest {
    pub version: u32,
    pub action: RestoreAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct RestoreTotals {
    pub total_bytes: u64,
    pub total_objects: u64,
    pub loaded_bytes: u64,
    pub loaded_objects: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RestoreReply {
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, flatten, skip_serializing_if = "Option::is_none")]
    pub totals: Option<RestoreTotals>,
}

impl RestoreReply {
    pub fn ok() -> Self {
        Self {
            status: Status::Ok,
            error: None,
            warnings: vec![],
            totals: None,
        }
    }

    pub fn error(error: &str) -> Self {
        Self {
            status: Status::Error,
            error: Some(String::from(error)),
            ..Self::ok()
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum RestoreObjectState {
    Loading,
    Loaded,
    Failed,
    Discarded,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RestoreProgress {
    pub name: String,
    pub state: RestoreObjectState,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub loaded_bytes: u64,
    pub loaded_objects: u64,
    pub failed_objects: u64,
    pub pending_objects: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum RestoreCompleteStatus {
    Ok,
    Partial,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct FailedObject {
    pub name: String,
    pub error: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RestoreComplete {
    pub status: RestoreCompleteStatus,
    #[serde(default)]
    pub failed: Vec<FailedObject>,
}

macro_rules! message_type {
    ($type:ty, $name:literal) => {
        impl MessageType for $type {
            fn message_type() -> String {
                String::from($name)
            }
        }
    };
}

message_type!(SuspendRequest, "suspend_request");
message_type!(SuspendReply, "suspend_reply");
message_type!(SuspendProgress, "suspend_progress");
message_type!(SuspendComplete, "suspend_complete");
message_type!(RestoreRequest, "restore_request");
message_type!(RestoreReply, "restore_reply");
message_type!(RestoreProgress, "restore_progress");
message_type!(RestoreComplete, "restore_complete");
