//! The OpenAI Responses wire shapes this gateway accepts on
//! `POST /v1/responses`.
//!
//! Only the fields the gateway can honour are declared; the protocol carries
//! many more (`store`, `previous_response_id`, `conversation`, `include`,
//! `metadata`, `parallel_tool_calls`) and serde drops them unread. There is no
//! stored conversation here — every request is a self-contained transcript —
//! so accepting those keys and ignoring them is the honest behaviour, while
//! declaring them would promise state the gateway does not keep.
//!
//! Input items are read through one tolerant item shape rather than a tagged
//! enum: a client may send a bare `{role, content}` message with no `type` key,
//! and an unknown item kind must be skipped instead of failing the request.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::constants;
use crate::error::APIError;

/// The `input` field: a plain string, or a list of input items.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum ResponsesInput {
    Text(String),
    Items(Vec<ResponsesInputItem>),
}

/// One entry of `input`. The fields a given `type` uses are all optional so a
/// kind this build does not map can be recognised and skipped.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ResponsesInputItem {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ResponsesContent>,
    /// `function_call` and `function_call_output` link through this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// A `function_call` argument blob: a JSON string, not an object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<ResponsesToolOutput>,
}

/// Message content: a plain string or a list of content parts.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum ResponsesContent {
    Text(String),
    Parts(Vec<ResponsesContentPart>),
}

/// A content part. The protocol spells the same text three ways depending on
/// whether the item is client input or model output; all of them are text here.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type")]
pub enum ResponsesContentPart {
    #[serde(rename = "input_text")]
    InputText {
        #[serde(default)]
        text: String,
    },
    #[serde(rename = "output_text")]
    OutputText {
        #[serde(default)]
        text: String,
    },
    #[serde(rename = "text")]
    Text {
        #[serde(default)]
        text: String,
    },
    #[serde(rename = "input_image")]
    InputImage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_url: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_id: Option<String>,
    },
    /// Refusals, audio, files, and anything a newer upstream grows.
    #[serde(other)]
    Other,
}

/// The `output` field of a `function_call_output` item.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum ResponsesToolOutput {
    Text(String),
    Parts(Vec<Value>),
}

/// A tool declaration. The protocol flattens function tools (`name`,
/// `parameters` at the top level) instead of nesting them under `function`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ResponsesTool {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

/// `tool_choice` is a mode string or a named function selector.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum ResponsesToolChoice {
    Mode(String),
    Named {
        #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

/// `text.format` — the protocol's spelling of `response_format`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ResponsesText {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ResponsesTextFormat>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ResponsesTextFormat {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ResponsesReasoning {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// A Responses API request payload.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ResponsesRequest {
    pub model: String,
    pub input: ResponsesInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ResponsesTool>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ResponsesToolChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<ResponsesText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ResponsesReasoning>,
}

/// Parses a decoded responses body. Both required fields get their own message
/// so a client can tell a missing `input` from an unreadable one; every other
/// failure is the shared invalid-body envelope.
pub fn parse_responses_request(body: Value) -> Result<ResponsesRequest, APIError> {
    if body.get("model").is_none() {
        return Err(APIError::new(400, constants::gateway::MODEL_REQUIRED)
            .with_code(constants::ErrorCode::InvalidType)
            .with_param("model"));
    }
    if body.get("input").is_none() {
        return Err(
            APIError::new(400, constants::gateway::responses::INPUT_REQUIRED)
                .with_code(constants::ErrorCode::InvalidType)
                .with_param("input"),
        );
    }

    serde_json::from_value(body).map_err(|error| {
        APIError::new(400, constants::gateway::invalid_request_body(&error))
            .with_code(constants::ErrorCode::InvalidType)
    })
}
