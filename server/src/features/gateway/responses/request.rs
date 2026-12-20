//! Responses request → internal chat request.
//!
//! The gateway's provider drivers all speak OpenAI chat completions, so a
//! Responses payload is flattened onto that shape: `instructions` become a
//! leading system turn, `input` items become `messages`, and the tool/format
//! fields map onto their chat spellings. Input item kinds the chat protocol has
//! no counterpart for (`reasoning`, `item_reference`, `computer_call`, …) are
//! skipped rather than rejected: a transcript a client round-trips from an
//! earlier answer still contains them, and refusing the whole request would
//! make the route unusable for its main purpose.

use crate::clock;
use crate::constants;
use crate::error::APIError;
use crate::protocol::model::{
    ChatCompletionRequest, ChatContent, ChatMessage, ChatRole, ContentPart, ContentPartType,
    ImageDetail, ImageUrl, ReasoningOptions, ResponseFormat, ToolCall, ToolCallFunction,
    ToolCallKind, ToolChoice, ToolChoiceFunction, ToolChoiceMode, ToolChoiceNamed, ToolDefinition,
    ToolFunction, ToolKind,
};

use super::types::{
    ResponsesContent, ResponsesContentPart, ResponsesInput, ResponsesInputItem, ResponsesRequest,
    ResponsesTextFormat, ResponsesTool, ResponsesToolChoice, ResponsesToolOutput,
};

/// Converts a parsed Responses request into the internal chat contract and
/// applies the same bounds the chat route enforces. Borrowed rather than owned
/// so the handler keeps the payload for the response echo fields.
pub fn responses_to_chat_request(
    request: &ResponsesRequest,
) -> Result<ChatCompletionRequest, APIError> {
    let ResponsesRequest {
        model,
        input,
        instructions,
        stream,
        max_output_tokens,
        temperature,
        top_p,
        user,
        tools,
        tool_choice,
        text,
        reasoning,
    } = request.clone();

    let mut messages: Vec<ChatMessage> = Vec::new();
    if let Some(instructions) = instructions.filter(|text| !text.is_empty()) {
        messages.push(plain_message(
            ChatRole::System,
            ChatContent::Text(instructions),
        ));
    }
    match input {
        ResponsesInput::Text(text) => {
            messages.push(plain_message(ChatRole::User, ChatContent::Text(text)));
        }
        ResponsesInput::Items(items) => {
            for item in items {
                push_item(&mut messages, item);
            }
        }
    }

    if messages.is_empty() {
        return Err(
            APIError::new(400, constants::gateway::responses::INPUT_EMPTY)
                .with_code(constants::ErrorCode::InvalidRequest)
                .with_param("input"),
        );
    }

    let chat_request = ChatCompletionRequest {
        model,
        messages,
        stream,
        stream_options: None,
        temperature,
        top_p,
        n: None,
        stop: None,
        max_tokens: max_output_tokens,
        presence_penalty: None,
        frequency_penalty: None,
        user,
        tools: convert_tools(tools),
        tool_choice: convert_tool_choice(tool_choice),
        response_format: text.and_then(|text| convert_text_format(text.format)),
        reasoning_effort: reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.effort.clone()),
        reasoning: reasoning.map(|reasoning| ReasoningOptions {
            effort: reasoning.effort,
            summary: reasoning.summary,
        }),
        thinking: None,
        enable_thinking: None,
        thinking_budget: None,
        prompt_cache_key: None,
        prompt_cache_retention: None,
        // The caller came in on the Responses route, so a provider that can
        // answer in kind mirrors it instead of being flattened to chat.
        responses_api: true,
    };
    chat_request.validate()?;

    Ok(chat_request)
}

fn plain_message(role: ChatRole, content: ChatContent) -> ChatMessage {
    ChatMessage {
        role,
        content,
        name: None,
        tool_calls: None,
        tool_call_id: None,
        cache_control: None,
        reasoning_content: None,
    }
}

fn push_item(messages: &mut Vec<ChatMessage>, item: ResponsesInputItem) {
    match item.kind.as_deref() {
        Some("function_call") => {
            let call = ToolCall {
                // A call replayed from an earlier answer always carries
                // `call_id`; a hand-written one may not, and an upstream
                // rejects an empty id, so one is minted instead.
                id: item
                    .call_id
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| format!("call_{}", clock::now_ms())),
                kind: ToolCallKind::Function,
                function: ToolCallFunction {
                    name: item.name.unwrap_or_default(),
                    arguments: item
                        .arguments
                        .filter(|arguments| !arguments.is_empty())
                        .unwrap_or_else(|| "{}".to_owned()),
                },
            };
            // Consecutive calls belong to one assistant turn, which is how the
            // chat protocol expects parallel tool calls to arrive.
            if item.role.as_deref() != Some("assistant")
                && let Some(last) = messages.last_mut()
                && last.role == ChatRole::Assistant
                && let Some(calls) = last.tool_calls.as_mut()
            {
                calls.push(call);
                return;
            }
            let mut message = plain_message(ChatRole::Assistant, ChatContent::Null);
            message.tool_calls = Some(vec![call]);
            messages.push(message);
        }
        Some("function_call_output") => {
            let mut message = plain_message(ChatRole::Tool, tool_output_to_content(item.output));
            message.tool_call_id = item.call_id;
            messages.push(message);
        }
        Some("reasoning") | Some("item_reference") => {}
        _ => {
            let role = match item.role.as_deref() {
                Some("assistant") => ChatRole::Assistant,
                Some("system") => ChatRole::System,
                Some("developer") => ChatRole::Developer,
                Some("tool") => ChatRole::Tool,
                _ => ChatRole::User,
            };
            messages.push(plain_message(role, content_to_chat(item.content)));
        }
    }
}

fn tool_output_to_content(output: Option<ResponsesToolOutput>) -> ChatContent {
    match output {
        None => ChatContent::Null,
        Some(ResponsesToolOutput::Text(text)) => ChatContent::Text(text),
        Some(ResponsesToolOutput::Parts(parts)) => {
            let texts: Vec<String> = parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(|text| text.as_str())
                        .map(str::to_owned)
                })
                .collect();
            if texts.is_empty() {
                ChatContent::Text(parts_to_text(&parts))
            } else {
                ChatContent::Text(texts.join("\n"))
            }
        }
    }
}

fn parts_to_text(parts: &[serde_json::Value]) -> String {
    parts
        .iter()
        .filter(|part| part.is_object())
        .filter_map(|part| serde_json::to_string(part).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

fn content_to_chat(content: Option<ResponsesContent>) -> ChatContent {
    match content {
        None => ChatContent::Null,
        Some(ResponsesContent::Text(text)) => ChatContent::Text(text),
        Some(ResponsesContent::Parts(parts)) => {
            let mut converted: Vec<ContentPart> = Vec::with_capacity(parts.len());
            for part in parts {
                match part {
                    ResponsesContentPart::InputText { text }
                    | ResponsesContentPart::OutputText { text }
                    | ResponsesContentPart::Text { text } => {
                        converted.push(text_part(text));
                    }
                    ResponsesContentPart::InputImage { image_url, file_id } => {
                        if let Some(part) = image_part(image_url, file_id) {
                            converted.push(part);
                        }
                    }
                    ResponsesContentPart::Other => {}
                }
            }
            if converted.is_empty() {
                ChatContent::Null
            } else {
                ChatContent::Parts(converted)
            }
        }
    }
}

fn text_part(text: String) -> ContentPart {
    ContentPart {
        kind: ContentPartType::Text,
        text: Some(text),
        image_url: None,
        cache_control: None,
    }
}

/// `input_image` carries either a URL string or an object with `url`/`detail`.
/// A `file_id` reference cannot be resolved here — the gateway never uploaded
/// the file — so that part is dropped instead of forwarded as an empty URL.
fn image_part(
    image_url: Option<serde_json::Value>,
    file_id: Option<String>,
) -> Option<ContentPart> {
    if file_id.is_some() && image_url.is_none() {
        return None;
    }

    let (url, detail) = match image_url {
        Some(serde_json::Value::String(url)) => (url, None),
        Some(serde_json::Value::Object(object)) => {
            let url = object.get("url").and_then(|url| url.as_str())?.to_owned();
            let detail = object
                .get("detail")
                .and_then(|detail| detail.as_str())
                .map(str::to_owned);
            (url, detail)
        }
        _ => return None,
    };
    let detail = detail.and_then(|detail| match detail.as_str() {
        "low" => Some(ImageDetail::Low),
        "high" => Some(ImageDetail::High),
        "auto" => Some(ImageDetail::Auto),
        _ => None,
    });

    Some(ContentPart {
        kind: ContentPartType::ImageUrl,
        text: None,
        image_url: Some(ImageUrl { url, detail }),
        cache_control: None,
    })
}

/// Hosted tool kinds (`web_search_preview`, `file_search`, `code_interpreter`)
/// are executed by OpenAI, not by this gateway, so only function tools are
/// forwarded; the rest are dropped rather than sent upstream as unusable
/// definitions.
fn convert_tools(tools: Option<Vec<ResponsesTool>>) -> Option<Vec<ToolDefinition>> {
    let tools: Vec<ToolDefinition> = tools
        .unwrap_or_default()
        .into_iter()
        .filter_map(|tool| {
            if tool.kind != "function" {
                return None;
            }
            Some(ToolDefinition {
                kind: ToolKind::Function,
                function: ToolFunction {
                    name: tool.name?,
                    description: tool.description,
                    parameters: tool.parameters,
                },
                cache_control: None,
            })
        })
        .collect();

    if tools.is_empty() { None } else { Some(tools) }
}

fn convert_tool_choice(choice: Option<ResponsesToolChoice>) -> Option<ToolChoice> {
    match choice? {
        ResponsesToolChoice::Mode(mode) => match mode.as_str() {
            "auto" => Some(ToolChoice::Mode(ToolChoiceMode::Auto)),
            "none" => Some(ToolChoice::Mode(ToolChoiceMode::None)),
            "required" => Some(ToolChoice::Mode(ToolChoiceMode::Required)),
            _ => None,
        },
        ResponsesToolChoice::Named { name, .. } => Some(ToolChoice::Named(ToolChoiceNamed {
            kind: ToolKind::Function,
            function: ToolChoiceFunction { name: name? },
        })),
    }
}

fn convert_text_format(format: Option<ResponsesTextFormat>) -> Option<ResponseFormat> {
    let format = format?;
    match format.kind.as_str() {
        "json_object" => Some(ResponseFormat {
            kind: "json_object".to_owned(),
            json_schema: None,
            name: None,
            strict: None,
        }),
        "json_schema" => Some(ResponseFormat {
            kind: "json_schema".to_owned(),
            json_schema: Some(serde_json::json!({
                "name": format.name,
                "schema": format.schema,
                "strict": format.strict,
            })),
            name: format.name,
            strict: format.strict,
        }),
        // `text` is the default and has no chat counterpart.
        _ => None,
    }
}
