//! Classify one stream item for `StreamSpanTiming::hold_until_first_content`.

use xai_grok_sampling_types::rs;

use crate::span_timing::ItemClass;

fn responses_event_has_content(event: &rs::ResponseStreamEvent) -> bool {
    use rs::ResponseStreamEvent as Event;
    match event {
        Event::ResponseReasoningTextDelta(event) => !event.delta.is_empty(),
        Event::ResponseReasoningSummaryTextDelta(event) => !event.delta.is_empty(),
        Event::ResponseOutputTextDelta(event) => !event.delta.is_empty(),
        Event::ResponseRefusalDelta(event) => !event.delta.is_empty(),
        Event::ResponseFunctionCallArgumentsDelta(event) => !event.delta.is_empty(),
        Event::ResponseCustomToolCallInputDelta(event) => !event.delta.is_empty(),
        Event::ResponseMCPCallArgumentsDelta(event) => !event.delta.is_empty(),
        Event::ResponseCodeInterpreterCallCodeDelta(event) => !event.delta.is_empty(),
        Event::ResponseOutputItemAdded(event) => output_item_is_tool_call(&event.item),
        Event::ResponseImageGenerationCallPartialImage(_)
        | Event::ResponseImageGenerationCallCompleted(_) => true,
        Event::ResponseCreated(_)
        | Event::ResponseInProgress(_)
        | Event::ResponseQueued(_)
        | Event::ResponseOutputTextDone(_)
        | Event::ResponseRefusalDone(_)
        | Event::ResponseFunctionCallArgumentsDone(_)
        | Event::ResponseReasoningSummaryTextDone(_)
        | Event::ResponseReasoningTextDone(_)
        | Event::ResponseMCPCallArgumentsDone(_)
        | Event::ResponseCodeInterpreterCallCodeDone(_)
        | Event::ResponseCustomToolCallInputDone(_)
        | Event::ResponseFailed(_)
        | Event::ResponseCompleted(_)
        | Event::ResponseIncomplete(_)
        | Event::ResponseOutputItemDone(_)
        | Event::ResponseContentPartAdded(_)
        | Event::ResponseContentPartDone(_)
        | Event::ResponseFileSearchCallInProgress(_)
        | Event::ResponseFileSearchCallSearching(_)
        | Event::ResponseFileSearchCallCompleted(_)
        | Event::ResponseWebSearchCallInProgress(_)
        | Event::ResponseWebSearchCallSearching(_)
        | Event::ResponseWebSearchCallCompleted(_)
        | Event::ResponseReasoningSummaryPartAdded(_)
        | Event::ResponseReasoningSummaryPartDone(_)
        | Event::ResponseImageGenerationCallGenerating(_)
        | Event::ResponseImageGenerationCallInProgress(_)
        | Event::ResponseMCPCallCompleted(_)
        | Event::ResponseMCPCallFailed(_)
        | Event::ResponseMCPCallInProgress(_)
        | Event::ResponseMCPListToolsCompleted(_)
        | Event::ResponseMCPListToolsFailed(_)
        | Event::ResponseMCPListToolsInProgress(_)
        | Event::ResponseCodeInterpreterCallInProgress(_)
        | Event::ResponseCodeInterpreterCallInterpreting(_)
        | Event::ResponseCodeInterpreterCallCompleted(_)
        | Event::ResponseOutputTextAnnotationAdded(_)
        | Event::ResponseError(_) => false,
    }
}

fn output_item_is_tool_call(item: &rs::OutputItem) -> bool {
    use rs::OutputItem;
    match item {
        OutputItem::FunctionCall(_)
        | OutputItem::CustomToolCall(_)
        | OutputItem::WebSearchCall(_)
        | OutputItem::FileSearchCall(_)
        | OutputItem::ComputerCall(_)
        | OutputItem::ImageGenerationCall(_)
        | OutputItem::CodeInterpreterCall(_)
        | OutputItem::LocalShellCall(_)
        | OutputItem::ShellCall(_)
        | OutputItem::ApplyPatchCall(_)
        | OutputItem::McpCall(_) => true,
        OutputItem::Message(_)
        | OutputItem::Reasoning(_)
        | OutputItem::Compaction(_)
        | OutputItem::McpListTools(_)
        | OutputItem::McpApprovalRequest(_)
        | OutputItem::ShellCallOutput(_)
        | OutputItem::ApplyPatchCallOutput(_) => false,
    }
}

fn responses_event_is_error(event: &rs::ResponseStreamEvent) -> bool {
    use rs::ResponseStreamEvent as Event;
    matches!(event, Event::ResponseFailed(_) | Event::ResponseError(_))
}

fn responses_event_is_end(event: &rs::ResponseStreamEvent) -> bool {
    use rs::ResponseStreamEvent as Event;
    matches!(
        event,
        Event::ResponseCompleted(_) | Event::ResponseIncomplete(_)
    )
}

pub(crate) fn responses_event_class(event: &rs::ResponseStreamEvent) -> ItemClass {
    if responses_event_is_error(event) {
        ItemClass::Error
    } else if responses_event_has_content(event) {
        ItemClass::Content
    } else if responses_event_is_end(event) {
        ItemClass::End
    } else {
        ItemClass::Other
    }
}
